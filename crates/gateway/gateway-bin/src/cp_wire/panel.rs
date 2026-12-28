//! Full control-plane panel assembly (`/api/panel/*`, `/admin/*`), ported from
//! `vm2d/src/wire/panel.rs` onto `kin-gateway`'s shared `GatewayStore`, `SchedulerEngine`,
//! `PriceCatalog`, `SpecRegistry`, `HostCredentialsService`, `CodexKernelSupervisor`, and
//! `cp_routes/*`.
//!
//! Key adaptations for `vm2api`:
//! - Preserves outer `cp_routes/*` override routes via `vm2_panel::app::panel_app_with` +
//!   Extensions (`Arc<GeminiPanel>`, `Arc<CpRoutesState>`);
//! - Preserves PR #4294 Codex runtime merge in [`FileSlotData::records`] and `GptPolicyCache` in
//!   `PanelModelCatalog` + `HostPatchRuntime` + `P6Runtime`;
//! - Wires `GatewayCatalogSyncs` into `PanelModelCatalog` so Claude & Gemini `/model-policy/sync*`
//!   work end-to-end;
//! - Wires `GitHubReleaseSource` into `ReleaseDeps` and mounts `.release(...)`;
//! - Wires `GatewayCacheMetricsProvider` into `usage.cache.set_metrics_provider(...)` and
//!   `GatewayPriceEngine` into `UsageDeps` for real dual-Redis `dbmetrics` and `/pricing/reprice`;
//! - Sets `ManagerApi.creator_columns = true` (PG migration `030`) and full `RoutingRuntime`
//!   limits (`max_body_bytes` 128 MiB, `stream_idle_fallback_ms`, `slot_capacity_default_enabled`,
//!   `usage`, `notify`, `apply_boot_logging`);
//! - Zero `vm2-dataplane` imports and zero `#[cfg(test)]` blocks.

use crate::cp_routes::CpRoutesState;
use crate::cp_routes::codex_cred_runtime::GptPolicyCache;
use crate::cp_wire::catalog::{GatewayCatalogSyncs, PanelModelCatalog, kernel_sync};
use crate::cp_wire::host::HostPlane;
use crate::cp_wire::p6::HostPatchRuntime;
use crate::cp_wire::p6r::{P6Runtime, SlotOwnership};
use crate::cp_wire::p10live::{
    LiveListInputs, ProcessAccountQuota, ProcessDashboardFacts, ProcessOauthWorker,
    ProcessPoolLive, ProcessSchedulerView, ProcessUsageProbe,
};
use crate::cp_wire::panel_facts::EngineSchedulerControl;
use crate::cp_wire::panelwb::{
    OutboundProfile, PanelPrices, PersonaPreviewVars, ScopeSlots, evidence_store,
    slot_identity_map, slot_lifecycle_detail, slot_lifecycles,
};
use crate::cp_wire::pool_source::{OwnedSlots, ProcessPoolSeats};
use crate::cp_wire::release::{GatewayCacheMetricsProvider, GitHubReleaseSource};
use crate::cp_wire::slots::{ClusterFacts, ResyncCallback, SlotPlane};
use gateway_proto::spec::SpecRegistry;
use gateway_store::{AuthStore as _, GatewayStore};
use gateway_upstream::pricing::PriceCatalog;
use scheduler_core::SchedulerEngine;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use vm2_catalog::PolicyStore;
use vm2_core::role::RoleCell;
use vm2_gemini_admin::axum_routes as gemini_axum_routes;
use vm2_gemini_admin::panel::GeminiPanel;
use vm2_gemini_admin::terminal::TerminalBridge;
use vm2_hostports::credentials::HostCredentialsService;
use vm2_panel::handlers::release::ReleaseDeps;
use vm2_panel::routing::RoutingRuntime;
use vm2_panel::services::{ManagedKeyOutcome, PanelData, SlotDirectory};
use vm2_panel::store::{PgSessions, PgSettings, PgUsers};
use vm2_panel::{Env as PanelEnv, PanelConfig, PanelState, PanelStateBuilder};
use vm2_sched_helpers::dataplane::uds::KernelClient;
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slotjobs::host_memory::HostMemoryPressure;

// ----------------------------------------------------------------------------- helpers

pub fn active_vm_id(project_root: &Path) -> Option<String> {
    let p = project_root.join("vms").join("active.json");
    let text = std::fs::read_to_string(p).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    v.get("active_vm")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub fn parse_worker_json(bytes: &[u8], status: u16) -> Value {
    let text = String::from_utf8_lossy(bytes);
    match vm2_core::jscompat_local::json::parse(&text) {
        Ok(v) => v,
        Err(_) if status == 413 => json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "code": "body_too_large",
                "message": "Request body exceeds the slot kernel limit",
                "details": { "retryable": false }
            }
        }),
        Err(_) => json!({
            "type": "error",
            "error": {
                "type": "worker_error",
                "code": "worker_invalid_json",
                "message": vm2_core::jscompat_local::string::utf16_prefix(&text, 400)
            }
        }),
    }
}

pub fn slot_account_id(vm: &Value, project_root: &Path, vm_id: &str) -> String {
    if vm2_schedcfg::codex::is_codex_vm(vm) {
        return [
            "/codex/chatgpt_account_id",
            "/codex/account_id",
            "/org_uuid",
        ]
        .into_iter()
        .filter_map(|path| vm.pointer(path)?.as_str())
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or(vm_id)
        .to_owned();
    }
    let home = project_root.join("vms").join(vm_id).join("cli-home");
    let cred = vm2_oauth::credfile::read_worker_credential_file(&home);
    cred.as_ref()
        .and_then(|c| c.get("account_uuid"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            vm.pointer("/claude/account_uuid")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(vm_id)
        .to_owned()
}

fn vm_value(vm: &vm2_slot::jscompat_local::json::JsObject) -> Value {
    vm2_slot::json_bridge::to_serde(&JsValue::Object(vm.clone()))
}

pub fn panel_env(env: &vm2_core::EnvMap) -> PanelEnv {
    PanelEnv::from_pairs(env.iter())
}

// ----------------------------------------------------------------------------- slot directory & data

/// `listVms(projectRoot)` credential-free summaries from the slot records.
pub struct SlotRecordsDirectory {
    pub vm_store: Arc<vm2_slot::vm_file::VmStore>,
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
    pub store: Option<vm2_store::Store>,
}

#[async_trait::async_trait]
impl SlotDirectory for SlotRecordsDirectory {
    async fn list_views(&self) -> Vec<Value> {
        let now = vm2_jscompat::time::now_millis();
        let routing = (self.routing)();
        let scanned = vm2_slot::vm_file::scan_vm_records(&self.vm_store.vms_dir()).0;
        let has_codex = scanned
            .iter()
            .any(|(_, vm)| vm2_slot::kind::is_codex_vm(&JsValue::Object(vm.clone())));
        let rt_by_id = if has_codex {
            load_codex_runtime_map(self.store.as_ref())
                .await
                .unwrap_or_default()
        } else {
            std::collections::HashMap::new()
        };
        scanned
            .iter()
            .map(|(id, vm)| {
                let mut val = vm_value(vm);
                if vm2_schedcfg::codex::is_codex_vm(&val) {
                    val = vm2_schedcfg::codex::merge_codex_runtime_into_vm(
                        &val,
                        rt_by_id.get(id),
                        now,
                    );
                }
                vm2_panel::handlers::slots::summary::summarize_vm_with_routing(
                    &val,
                    now,
                    Some(&routing),
                )
            })
            .collect()
    }

    async fn reclaim_assigned(&self, owner_user_id: &str) -> Result<Vec<String>, String> {
        use vm2_panel::handlers::slots::summary::{normalize_owner, vm_origin_of};
        let mut reclaimed = Vec::new();
        let owner = normalize_owner(Some(&Value::from(owner_user_id)));
        if owner.is_none() {
            return Ok(reclaimed);
        }
        for (id, vm) in vm2_slot::vm_file::scan_vm_records(&self.vm_store.vms_dir()).0 {
            let v = vm_value(&vm);
            let has_id = v
                .get("id")
                .is_some_and(|x| vm2_core::jscompat_local::value::truthy(Some(x)));
            if !has_id
                || normalize_owner(v.get("owner_user_id")) != owner
                || vm_origin_of(&v) != "admin_assigned"
            {
                continue;
            }
            self.vm_store
                .patch(&id, |rec| {
                    rec.set("owner_user_id", JsValue::Null);
                    rec.set("origin", "platform");
                    vm2_slot::vm_file::Patch::Mutated
                })
                .map_err(|e| e.to_string())?;
            reclaimed.push(id);
        }
        Ok(reclaimed)
    }
}

#[async_trait::async_trait]
impl vm2_panel::p7::SlotViews for SlotRecordsDirectory {
    async fn list(&self) -> Vec<Value> {
        self.list_views().await
    }
}

/// P10's legacy slot registry for `/admin/vms*` and the dashboard.
pub struct FileLegacySlots {
    pub vm_store: Arc<vm2_slot::vm_file::VmStore>,
    pub project_root: PathBuf,
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
    pub store: Option<vm2_store::Store>,
}

async fn load_codex_runtime_map(
    store: Option<&vm2_store::Store>,
) -> Option<std::collections::HashMap<String, Value>> {
    let Some(st) = store else {
        return Some(Default::default());
    };
    let rows = st.codex_slot_runtime().list_all().await.ok()?;
    rows.into_iter()
        .map(|rec| {
            let id = rec.vm_id.clone();
            serde_json::to_value(rec).ok().map(|v| (id, v))
        })
        .collect()
}

#[async_trait::async_trait]
impl vm2_panel::p10::LegacySlots for FileLegacySlots {
    async fn list(&self) -> Vec<Value> {
        self.list_snapshot().await.0
    }

    async fn list_snapshot(&self) -> (Vec<Value>, bool) {
        let now = vm2_jscompat::time::now_millis();
        let routing = (self.routing)();
        let (scanned, skipped) = vm2_slot::vm_file::scan_vm_records(&self.vm_store.vms_dir());
        let has_codex = scanned
            .iter()
            .any(|(_, vm)| vm2_slot::kind::is_codex_vm(&JsValue::Object(vm.clone())));
        let rt_by_id = if has_codex {
            load_codex_runtime_map(self.store.as_ref()).await
        } else {
            Some(Default::default())
        };
        let complete = skipped.is_empty() && rt_by_id.is_some();
        let rt_by_id = rt_by_id.unwrap_or_default();
        let mut out = Vec::with_capacity(scanned.len());
        for (id, vm) in scanned {
            let mut val = vm_value(&vm);
            if vm2_schedcfg::codex::is_codex_vm(&val) {
                val =
                    vm2_schedcfg::codex::merge_codex_runtime_into_vm(&val, rt_by_id.get(&id), now);
            }
            out.push(
                vm2_panel::handlers::slots::summary::summarize_vm_with_routing(
                    &val,
                    now,
                    Some(&routing),
                ),
            );
        }
        (out, complete)
    }

    async fn summary(&self, id: &str) -> Option<Value> {
        let vm = self.vm_store.read(id).ok().flatten()?;
        let now = vm2_jscompat::time::now_millis();
        let routing = (self.routing)();
        let mut val = vm_value(&vm);
        if vm2_schedcfg::codex::is_codex_vm(&val) {
            let rt = match &self.store {
                Some(st) => st
                    .codex_slot_runtime()
                    .get(id)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|rec| serde_json::to_value(rec).ok()),
                None => None,
            };
            val = vm2_schedcfg::codex::merge_codex_runtime_into_vm(&val, rt.as_ref(), now);
        }
        Some(
            vm2_panel::handlers::slots::summary::summarize_vm_with_routing(
                &val,
                now,
                Some(&routing),
            ),
        )
    }

    fn active_vm_id(&self) -> Option<String> {
        active_vm_id(&self.project_root)
    }

    async fn record(&self, id: &str) -> Option<Value> {
        self.vm_store
            .read(id)
            .ok()
            .flatten()
            .map(|vm| vm_value(&vm))
    }
}

/// P6's slot data source over `vm.json` files + Codex runtime merge + live list inputs + billing +
/// supplier tags + drawer kernel probes.
pub struct FileSlotData {
    pub vm_store: Arc<vm2_slot::vm_file::VmStore>,
    pub project_root: PathBuf,
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
    pub store: Option<vm2_store::Store>,
    pub live: Option<Arc<LiveListInputs>>,
    pub billing: Option<Arc<vm2_panel::billing_stats::BillingStats>>,
    pub tags: Option<Arc<vm2_hostports::stores::SupplierTagStore>>,
    pub detail: Option<Arc<SlotDetailKernel>>,
}

/// Drawer kernel probes (`rustKernelHealth` + `/internal/v1/telemetry/apply` via UDS).
pub struct SlotDetailKernel {
    pub host: Arc<HostPlane>,
    pub project_root: PathBuf,
    pub darwin_nodes: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
}

struct DetailProbe<'a> {
    k: &'a SlotDetailKernel,
    vm: &'a Value,
    routing: &'a Value,
    timeout_ms: u64,
}

#[async_trait::async_trait]
impl vm2_panel::handlers::slots::process_status::ProcessProbe for DetailProbe<'_> {
    async fn health(&self) -> Result<Value, ()> {
        Ok(self
            .k
            .host
            .supervisor
            .health(self.vm, self.timeout_ms)
            .await)
    }

    async fn telemetry_apply(&self, body: Value) -> (u16, Value) {
        kernel_telemetry_apply(&self.k.project_root, self.vm, &body, self.timeout_ms).await
    }

    fn guest_identity(&self) -> vm2_slot::kernel_config::GuestIdentity {
        self.k.host.exec_deps.guest_identity(self.vm, self.routing)
    }
}

pub async fn kernel_telemetry_apply(
    project_root: &Path,
    vm: &Value,
    body: &Value,
    timeout_ms: u64,
) -> (u16, Value) {
    let transport = |code: &str| {
        (
            0,
            json!({ "error": { "code": code, "message": "Slot control request failed" } }),
        )
    };
    let exec = vm2_kernelops::health::KernelExec::new(project_root, vm);
    let paths = vm2_kernelops::health::kernel_paths(&exec);
    let Some(socket) = paths.socket_path else {
        return transport("worker_socket_missing");
    };
    let token = paths
        .token_path
        .and_then(|t| std::fs::read_to_string(t).ok())
        .map(|t| t.trim().to_owned())
        .unwrap_or_default();
    if token.is_empty() {
        return transport("worker_token_missing");
    }
    let t = std::time::Duration::from_millis(timeout_ms);
    let client = KernelClient::default();
    let call = async {
        let mut res = client
            .request(
                &socket,
                http::Method::POST,
                "/internal/v1/telemetry/apply",
                &[
                    ("x-kin-internal-token", token.clone()),
                    ("x-internal-token", token.clone()),
                ],
                bytes::Bytes::from(body.to_string()),
                Some(t),
                Some(t),
            )
            .await
            .ok()?;
        let status = res.status.as_u16();
        let bytes = res.body.collect(16_384).await.ok()?;
        Some((status, parse_worker_json(&bytes, status)))
    };
    match tokio::time::timeout(t, call).await {
        Ok(Some(r)) => r,
        _ => transport("worker_transport_error"),
    }
}

pub fn darwin_node_ids(nodes: &[Value]) -> Vec<String> {
    nodes
        .iter()
        .filter(|n| n.get("platform").and_then(Value::as_str) == Some("darwin"))
        .filter_map(|n| n.get("id").map(vm2_store::jscompat_local::to_js_string))
        .collect()
}

impl SlotDetailKernel {
    pub async fn kernel_health(&self, vm: &Value) -> Value {
        self.host.supervisor.health(vm, 600).await
    }

    pub async fn process_status(&self, vm: &Value, routing: &Value) -> Value {
        let node = vm
            .get("node_id")
            .filter(|v| vm2_core::jscompat_local::value::truthy(Some(v)))
            .map(vm2_store::jscompat_local::to_js_string);
        let native = node.is_some_and(|n| (self.darwin_nodes)().contains(&n));
        let probe = DetailProbe {
            k: self,
            vm,
            routing,
            timeout_ms: 2500,
        };
        vm2_panel::handlers::slots::process_status::read_slot_process_status(
            vm, routing, native, &probe,
        )
        .await
    }
}

/// `readSanitizedCodexComputerProfile(projectRoot, vm)` of every Codex record (panel-api.mjs:308).
/// `openai_degradation` for every Codex VM row (never-probed slots as `unknown`), with the
/// plugin's scheduled-round eligibility and next-check time. Non-Codex rows get no entry.
fn openai_degradation_views(
    records: &[Value],
    states: &HashMap<String, vm2_store::repos::plugins::PluginSlotStateRecord>,
    sched: &vm2_monitors::openai_degraded::ScheduleContext,
) -> HashMap<String, Value> {
    records
        .iter()
        .filter(|v| vm2_schedcfg::codex::is_codex_vm(v))
        .filter_map(|v| {
            let id = v.get("id").and_then(Value::as_str)?;
            let status = v.get("status").and_then(Value::as_str).unwrap_or("stopped");
            Some((id.to_owned(), sched.vm_view(status, states.get(id))))
        })
        .collect()
}

fn codex_computer_profiles(
    project_root: &std::path::Path,
    records: &[Value],
) -> std::collections::HashMap<String, Value> {
    let mut out = std::collections::HashMap::new();
    for vm in records {
        let Some(id) = vm.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !vm2_schedcfg::codex::is_codex_vm(vm) || !vm2_slot::vm_file::is_valid_vm_id(id) {
            continue;
        }
        let dir = project_root.join("data").join("computers").join(id);
        let Some(profile) =
            vm2_slot::identity::unified::read_computer_profile(&dir.to_string_lossy())
        else {
            continue;
        };
        if let Some(p) = vm2_slot::identity::unified::sanitize_computer_profile_for_api(
            &JsValue::Object(profile),
        ) {
            out.insert(
                id.to_owned(),
                vm2_slot::json_bridge::to_serde(&JsValue::Object(p)),
            );
        }
    }
    out
}

impl FileSlotData {
    async fn inputs_with(
        &self,
        records: &[Value],
        bypass: bool,
        live_cache_ms: f64,
    ) -> vm2_panel::handlers::slots::ListInputs {
        let mut phases: Vec<(&'static str, u64)> = Vec::new();
        // Lifecycles, identities and the degradation plugin state are independent reads.
        let (lifecycles, slot_identities, degraded) = match &self.store {
            Some(st) => {
                let lifecycles = async {
                    let t = std::time::Instant::now();
                    (
                        slot_lifecycles(st, records).await,
                        t.elapsed().as_millis() as u64,
                    )
                };
                let identities = async {
                    let t = std::time::Instant::now();
                    (
                        slot_identity_map(st, records).await,
                        t.elapsed().as_millis() as u64,
                    )
                };
                let plugins = st.plugins();
                let degraded = async {
                    let id = vm2_monitors::openai_degraded::PLUGIN_ID;
                    let (states, rec) =
                        tokio::join!(plugins.slot_state_map(id), plugins.get_plugin(id));
                    states.ok().map(|m| (m, rec.ok().flatten()))
                };
                let ((l, l_ms), (i, i_ms), d) = tokio::join!(lifecycles, identities, degraded);
                phases.push(("lifecycles", l_ms));
                phases.push(("identities", i_ms));
                (l, i, d)
            }
            None => (None, None, None),
        };
        let (lifecycles, billing_restarted) = lifecycles.unzip();
        let mut inputs = vm2_panel::handlers::slots::ListInputs {
            active_vm: active_vm_id(&self.project_root),
            routing: (self.routing)(),
            lifecycles,
            billing_restarted: billing_restarted.unwrap_or_default(),
            slot_identities,
            phase_ms: phases,
            supplier_tags: self
                .tags
                .as_ref()
                .map(|t| t.map_for("vm").into_iter().collect())
                .unwrap_or_default(),
            ..Default::default()
        };
        if let Some(live) = &self.live {
            live.fill_with(records, &mut inputs, live_cache_ms).await;
        }
        inputs.codex_computer_profiles = codex_computer_profiles(&self.project_root, records);
        if let Some((states, plugin_rec)) = degraded {
            // Every Codex slot gets a view (never-probed ones as `unknown`) carrying the same
            // scheduled-round eligibility / next-check time the plugin page shows.
            let sched = vm2_monitors::openai_degraded::ScheduleContext::from_record(
                plugin_rec.as_ref(),
                vm2_jscompat::time::now_millis() as i64,
            );
            inputs.openai_degradation = openai_degradation_views(records, &states, &sched);
        }
        inputs.ipv6_enabled =
            vm2_panel::handlers::slots::view::ipv6_enabled_of(inputs.proxy_pool.as_ref());
        let t_billing = std::time::Instant::now();
        if let Some(b) = &self.billing {
            let windows = billing_windows(records, &inputs);
            inputs.billing = b.get(&windows, bypass).await.ok().map(|v| (*v).clone());
            inputs
                .phase_ms
                .push(("billing", t_billing.elapsed().as_millis() as u64));
        }
        inputs
    }
}

/// The quota windows `records` are billed over.
fn billing_windows(
    records: &[Value],
    inputs: &vm2_panel::handlers::slots::ListInputs,
) -> Vec<Value> {
    let now = vm2_jscompat::time::now_millis();
    let summaries: Vec<Value> = records
        .iter()
        .map(|r| {
            vm2_panel::handlers::slots::summary::summarize_vm_with_routing(
                r,
                now,
                Some(&inputs.routing),
            )
        })
        .collect();
    let accounts: Vec<Value> = inputs
        .account_snapshot
        .as_ref()
        .and_then(|s| s.get("accounts"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    vm2_panel::handlers::slots::billing::account_windows_for_billing(&accounts, &summaries, now)
}

pub(crate) fn apply_codex_samples(
    vm: &mut Value,
    samples: [scheduler_core::node_state::CodexPanelSample; 2],
    now: f64,
) {
    use scheduler_proto::codex_quota::{QuotaField, SampleOrder};
    use vm2_sched_helpers::dataplane::window;
    use vm2_schedcfg::codex_quota_record::{codex_reading_fields, stored_windows};
    if samples
        .iter()
        .all(|s| s.used.is_none() && s.reset.is_none())
    {
        return;
    }
    let usage = &vm["codex"]["usage"];
    let stored = codex_reading_fields(stored_windows(&vm["codex"]), None);
    let legacy_time = window::parse_timestamp_ms(usage.get("updated_at"))
        .or_else(|| window::parse_timestamp_ms(usage["snapshot"].get("updated_at")))
        .filter(|ms| *ms > 0.0)
        .map(|ms| ms as u64);
    let rows = usage["windows"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    // Admission buckets lose custom durations. Keep their original named windows.
    if rows
        .iter()
        .any(|w| !matches!(w["id"].as_str(), Some("5h" | "7d")))
    {
        return;
    }
    let mut snapshot = json!({"primary_used_percent":null});
    let mut changed = false;
    for (index, ((key, role, minutes), sample)) in
        [("5h", "secondary", 300), ("7d", "primary", 10080)]
            .into_iter()
            .zip(samples)
            .enumerate()
    {
        let row = rows.iter().find(|w| w["id"] == key).unwrap_or(&Value::Null);
        let mut pct = row.get("used_percent").cloned().unwrap_or_else(|| {
            json!(
                usage["quota"][format!("utilization_{key}")]
                    .as_f64()
                    .map(|v| v * 100.0)
            )
        });
        let mut reset = row
            .get("reset_at")
            .unwrap_or(&usage["quota"][format!("reset_{key}")])
            .clone();
        let wins = |field, value: &Value, at: u64, pending: bool| {
            let held = stored
                .get(field)
                .and_then(|v| v.at)
                .or_else(|| legacy_time.filter(|_| !value.is_null()));
            let order = if pending {
                SampleOrder::PassiveFrame
            } else {
                SampleOrder::Timestamp
            };
            order.accepts(Some(at), held, now as u64)
        };
        if let Some((ms, at)) = sample.reset
            && ms as f64 > now
            && wins(QuotaField::RESETS[index], &reset, at, sample.reset_pending)
        {
            reset = json!(window::iso(ms as f64));
            changed = true;
        }
        if let Some((used, at)) = sample.used
            && at as f64 + window::history_window_ms(key) > now
            && sample.reset.is_none_or(|(ms, _)| ms as f64 > now)
            && wins(QuotaField::WINDOWS[index], &pct, at, sample.used_pending)
        {
            pct = json!(used);
            changed = true;
            if window::parse_reset_ms(Some(&reset)) <= now {
                reset = Value::Null;
            }
        }
        let has_window = !pct.is_null() || !reset.is_null();
        snapshot[format!("{role}_window_minutes")] = if has_window {
            json!(minutes)
        } else {
            Value::Null
        };
        snapshot[format!("{role}_used_percent")] = pct;
        snapshot[format!("{role}_reset_at")] = reset;
    }
    if changed && vm["codex"].is_object() {
        let view = vm2_schedcfg::codex::build_codex_usage_view(Some(&snapshot), now);
        let usage = &mut vm["codex"]["usage"];
        if !usage.is_object() {
            *usage = json!({});
        }
        for key in ["quota", "limits", "windows"] {
            usage[key] = view[key].clone();
        }
    }
}

#[async_trait::async_trait]
impl vm2_panel::handlers::slots::SlotDataSource for FileSlotData {
    /// Scan slot records and merge live Codex slot runtime (PR #4294) into Codex slots.
    async fn records(&self) -> Vec<Value> {
        self.records_snapshot().await.0
    }

    async fn records_snapshot(&self) -> (Vec<Value>, bool) {
        let now = vm2_jscompat::time::now_millis();
        let dir = self.vm_store.vms_dir();
        let Ok((scanned, skipped)) =
            vm2_panel::swr::spawn_blocking_load(move || vm2_slot::vm_file::scan_vm_records(&dir))
                .await
        else {
            return (Vec::new(), false);
        };
        let mut complete = skipped.is_empty();
        let values: Vec<(String, Value)> = scanned
            .into_iter()
            .map(|(id, vm)| (id, vm_value(&vm)))
            .collect();
        // One statement for every Codex slot's runtime instead of one round trip per slot.
        let codex_ids: Vec<String> = values
            .iter()
            .filter(|(_, v)| vm2_schedcfg::codex::is_codex_vm(v))
            .map(|(id, _)| id.clone())
            .collect();
        let mut runtimes = match &self.store {
            Some(st) if !codex_ids.is_empty() => st
                .codex_slot_runtime()
                .list_by_ids(&codex_ids)
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!(error = %e, "[panel] codex slot runtime batch read failed");
                    complete = false;
                    Default::default()
                }),
            _ => Default::default(),
        };
        let mut out = Vec::with_capacity(values.len());
        for (id, val) in values {
            if vm2_schedcfg::codex::is_codex_vm(&val) {
                let rt = runtimes
                    .remove(id.trim())
                    .and_then(|rec| serde_json::to_value(rec).ok());
                let mut vm =
                    vm2_schedcfg::codex::merge_codex_runtime_into_vm(&val, rt.as_ref(), now);
                if let Some(live) = &self.live {
                    let grant = vm2_schedcfg::codex::quota_grant(&vm);
                    let samples = live
                        .engine
                        .codex_panel_samples(&format!("codex_vm:{id}"), &grant);
                    apply_codex_samples(&mut vm, samples, now);
                }
                out.push(vm);
            } else {
                out.push(val);
            }
        }
        (out, complete)
    }

    async fn inputs(
        &self,
        records: &[Value],
        bypass: bool,
    ) -> vm2_panel::handlers::slots::ListInputs {
        self.inputs_with(
            records,
            bypass,
            crate::cp_wire::live_cred_cache::LIVE_CREDENTIAL_CACHE_MS,
        )
        .await
    }

    async fn detail_inputs(
        &self,
        records: &[Value],
        bypass: bool,
    ) -> vm2_panel::handlers::slots::ListInputs {
        self.inputs_with(records, bypass, 0.0).await
    }

    async fn detail_facts(
        &self,
        id: &str,
        record: &Value,
        _bypass: bool,
    ) -> vm2_panel::handlers::slots::detail::DetailFacts {
        let now = vm2_jscompat::time::now_millis();
        let lifecycle = async {
            match &self.store {
                Some(st) => Some(
                    slot_lifecycle_detail(st, id, now)
                        .await
                        .unwrap_or(Value::Null),
                ),
                None => None,
            }
        };
        let identity = async {
            match &self.store {
                Some(st) => vm2_panel::slot_usage::resolve_slot_identity(st, id).await,
                None => None,
            }
        };
        let kernel = async {
            let Some(d) = &self.detail else {
                return (None, Value::Null);
            };
            let health = Some(d.kernel_health(record).await);
            let routing = (self.routing)();
            let status = d.process_status(record, &routing).await;
            (health, status)
        };
        let official = {
            let home = self.project_root.join("vms").join(id).join("cli-home");
            async move {
                tokio::task::spawn_blocking(move || {
                    vm2_slot::official_cc::read_status(&home)
                        .map(|o| vm2_slot::json_bridge::to_serde(&JsValue::Object(o)))
                })
                .await
                .ok()
                .flatten()
                .unwrap_or(Value::Null)
            }
        };
        let (lifecycle_detail, slot_identity, (kernel_health, process_status), official_cc) =
            tokio::join!(lifecycle, identity, kernel, official);
        vm2_panel::handlers::slots::detail::DetailFacts {
            lifecycle_detail,
            supplier_tag: self.tags.as_ref().and_then(|t| t.get("vm", id)),
            slot_identity,
            kernel_health,
            process_status,
            official_cc,
            ..Default::default()
        }
    }

    async fn supplier_tag(&self, id: &str) -> Option<Value> {
        self.tags.as_ref().and_then(|t| t.get("vm", id))
    }

    async fn detail_usage(
        &self,
        scope: &vm2_panel::handlers::slots::detail::BillingScope,
        facts: &mut vm2_panel::handlers::slots::detail::DetailFacts,
    ) {
        if let Some(st) = &self.store {
            vm2_panel::slot_usage::fill_detail_usage(st, scope, facts).await;
        }
    }

    async fn billing_since_change(
        &self,
        records: &[Value],
        inputs: &vm2_panel::handlers::slots::ListInputs,
        bypass: bool,
    ) -> Option<Value> {
        let billing = self.billing.as_ref()?;
        let cuts: Vec<_> = records
            .iter()
            .filter_map(|r| {
                let vm = r.get("id")?.as_str()?;
                let since_ms = (*inputs.billing_restarted.get(vm)?)?;
                Some(vm2_panel::billing_stats::OwnerCut {
                    vm: vm.to_owned(),
                    since_ms,
                })
            })
            .collect();
        if cuts.is_empty() {
            return None;
        }
        let mut windows = billing_windows(records, inputs);
        windows.retain(|w| cuts.iter().any(|c| w["vm_id"] == c.vm.as_str()));
        match billing.get_since_owner_change(&windows, cuts, bypass).await {
            Ok(v) => Some((*v).clone()),
            Err(error) => {
                tracing::warn!(%error, "[billing] usage since the change of tenant unavailable");
                None
            }
        }
    }

    fn has_lifecycle_tracker(&self) -> bool {
        self.store.is_some()
    }

    fn project(&self) -> Option<String> {
        Some(self.project_root.to_string_lossy().into_owned())
    }

    fn routing(&self) -> Option<Value> {
        Some((self.routing)())
    }
}

// ----------------------------------------------------------------------------- P7/P8/P3 helpers

/// P7 Gemini inventory backed by `HostApi::call("list", {})`.
pub struct HostGeminiInventory(
    pub Arc<std::sync::OnceLock<Arc<dyn vm2_gemini_admin::host_api::HostApi>>>,
);

#[async_trait::async_trait]
impl vm2_panel::p7::GeminiInventory for HostGeminiInventory {
    async fn env_ids(&self) -> Option<Vec<String>> {
        let host = self.0.get()?.clone();
        let listed = host.call("list", json!({})).await.ok()?;
        let list = listed.get("environments")?.as_array()?;
        Some(
            list.iter()
                .filter_map(|e| e.get("id").and_then(Value::as_str))
                .map(str::to_owned)
                .collect(),
        )
    }
}

/// Scheduler side effects of pool writes.
pub struct ResyncHooks {
    pub on_resync: ResyncCallback,
    pub engine: Arc<SchedulerEngine>,
    pub store: Arc<gateway_store::SchedulerPersistenceStore>,
}

#[async_trait::async_trait]
impl vm2_panel::p7::SchedulerHooks for ResyncHooks {
    fn config_changed(&self, reason: &str) {
        (self.on_resync)(reason);
    }

    async fn delete_sticky(
        &self,
        query: scheduler_proto::StickyQuery,
    ) -> Result<usize, &'static str> {
        let health = self.engine.health();
        if !health.bootstrapped || health.role != scheduler_proto::Role::Leader {
            return Err("scheduler_unavailable");
        }
        let result = self.engine.delete_sticky(&query);
        let (_, settled) = crate::handover::flush_scheduler_deltas(
            &self.engine,
            Some(&self.store),
            "panel-sticky",
        )
        .await;
        if !settled {
            return Err("sticky_persistence_failed");
        }
        Ok(result.deleted)
    }
}

/// Fallback migration runner when `HostPlane.node_runtime` is not initialized.
pub struct UnwiredMigrations {
    pub vm_store: Arc<vm2_slot::vm_file::VmStore>,
}

#[async_trait::async_trait]
impl vm2_panel::handlers::cluster_manager::MigrationRunner for UnwiredMigrations {
    async fn slot_exists(&self, vm_id: &str) -> bool {
        self.vm_store.read(vm_id).ok().flatten().is_some()
    }
    async fn job(&self, _vm_id: &str) -> Result<Option<Value>, vm2_cluster::ClusterError> {
        Ok(None)
    }
    async fn start(
        &self,
        _vm_id: &str,
        _body: &Value,
        _bind_subscription: bool,
    ) -> Result<Value, vm2_cluster::ClusterError> {
        Err(vm2_cluster::ClusterError::new(
            503,
            "slot_migration_unwired",
            "kin-gateway: slot migration is not wired (cluster node runtime absent)",
        ))
    }
}

/// Managed API key classifier for `/api/panel/*` & `/admin/*` backed by `GatewayStore::auth`:
/// valid client keys answer 403 `forbidden` on panel routes instead of 401 `invalid_api_key`.
pub struct DataPlaneManagedKeys(pub Arc<GatewayStore>);

#[async_trait::async_trait]
impl vm2_panel::services::ManagedKeyAuth for DataPlaneManagedKeys {
    async fn classify(&self, token: &str, _method: &str, _path: &str) -> ManagedKeyOutcome {
        let raw = token.trim();
        if raw.is_empty() {
            return ManagedKeyOutcome::Invalid;
        }
        match self.0.auth.authenticate_api_key(raw).await {
            Ok(Some(key)) if key.key_mode == gateway_store::KeyMode::ImageOnly => {
                ManagedKeyOutcome::Rejected {
                    status: http::StatusCode::FORBIDDEN,
                    body: serde_json::json!({"ok":false,"error":{"code":"image_only_key_forbidden","message":"Panel access denied"}}),
                    headers: Vec::new(),
                }
            }
            Ok(Some(_)) => ManagedKeyOutcome::Valid,
            Ok(None) | Err(_) => ManagedKeyOutcome::Invalid,
        }
    }
}

/// Per-key inflight counts from `GatewayStore::auth` + live panel request logs.
pub struct PanelKeyInflight {
    pub gateway_store: Arc<GatewayStore>,
    pub live: Arc<vm2_panel::live_logs::LiveLogs>,
}

impl vm2_panel::services::KeyInflight for PanelKeyInflight {
    fn process_inflight(&self, key_id: &str) -> u64 {
        self.gateway_store.auth.active_local_concurrency(key_id) as u64
    }

    fn live_inflight_by_key(&self) -> HashMap<String, u64> {
        self.live
            .inflight_by_key(vm2_jscompat::time::now_millis() as i64)
    }
}

/// P8 slot records (`getVm` / `listVms`).
pub struct P8Slots(pub Arc<vm2_slot::vm_file::VmStore>);

impl P8Slots {
    fn list_all(&self) -> Vec<Value> {
        vm2_panel::p8::SlotRecords::list(self)
    }
}

impl vm2_panel::p8::SlotRecords for P8Slots {
    fn get(&self, id: &str) -> Option<Value> {
        self.0.read(id).ok().flatten().map(|o| vm_value(&o))
    }
    fn list(&self) -> Vec<Value> {
        vm2_slot::vm_file::scan_vm_records(&self.0.vms_dir())
            .0
            .into_iter()
            .map(|(_, o)| vm_value(&o))
            .collect()
    }
}

/// Sync user lookup for P6 owner checks & P8 shop auth.
pub struct ShopPgUsers(pub deadpool_postgres::Pool);

fn block_on_cp<T: Send>(f: impl std::future::Future<Output = T> + Send) -> Option<T> {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            Some(tokio::task::block_in_place(|| h.block_on(f)))
        }
        _ => None,
    }
}

impl ShopPgUsers {
    pub fn exists_by_id(&self, id: &str) -> bool {
        vm2_panel::p8::wiring::ShopUsers::by_id(self, id).is_some()
    }
}

impl vm2_panel::p8::wiring::ShopUsers for ShopPgUsers {
    fn by_id(&self, id: &str) -> Option<(bool, String)> {
        let pool = self.0.clone();
        let id = id.to_owned();
        block_on_cp(async move {
            let c = pool.get().await.ok()?;
            let row = c
                .query_opt(
                    "SELECT status, role FROM users WHERE id = $1 AND deleted_at IS NULL",
                    &[&id],
                )
                .await
                .ok()??;
            let status: String = row.try_get::<_, String>(0).unwrap_or_default();
            Some((
                status == "active",
                row.try_get::<_, String>(1).unwrap_or_default(),
            ))
        })
        .flatten()
    }

    fn username_exists(&self, username: &str) -> bool {
        let pool = self.0.clone();
        let u = username.to_owned();
        block_on_cp(async move {
            let Ok(c) = pool.get().await else {
                return false;
            };
            c.query_opt(
                "SELECT 1 FROM users WHERE LOWER(username) = LOWER($1) AND deleted_at IS NULL",
                &[&u],
            )
            .await
            .ok()
            .flatten()
            .is_some()
        })
        .unwrap_or(false)
    }
}

/// Apply boot-time `logging` block from `routing.json` (`KIN_REQUEST_LOG_MODE` overrides `mode`).
pub fn apply_boot_logging(
    env: &vm2_core::EnvMap,
    routing: &Value,
    usage: &vm2_panel::usage::UsageDeps,
) {
    let Some(l) = routing
        .get("logging")
        .filter(|v| vm2_core::jscompat_local::value::truthy(Some(v)))
    else {
        return;
    };
    let env_mode = env.get("KIN_REQUEST_LOG_MODE").filter(|v| !v.is_empty());
    match (env_mode, l.get("mode")) {
        (Some(m), _) => usage.set_mode(m),
        (None, Some(Value::String(m))) => usage.set_mode(m),
        _ => {}
    }
    if l.get("muted_error_classes").is_some() {
        usage.set_muted(vm2_core::errors::class::resolve_muted_error_classes(
            l.get("muted_error_classes"),
        ));
    }
}

/// Resolve default per-key concurrency from live `routing.json` (`default_key_concurrency` →
/// `default_max_per_account` → `20.0`).
pub fn resolve_default_key_concurrency(routing: &Value) -> f64 {
    for ptr in [
        "/concurrency/default_key_concurrency",
        "/concurrency/default_max_per_account",
    ] {
        if let Some(v) = routing.pointer(ptr).filter(|v| !v.is_null()) {
            let n = vm2_store::jscompat_local::to_number(v);
            if n.is_finite() && n > 0.0 {
                return n;
            }
        }
    }
    20.0
}

/// Resolve `max_body_bytes` (default 128 MiB matching Node / `KIN_MAX_BODY`, falling back to
/// `cfg_max_body_bytes` when larger or explicitly configured).
pub fn resolve_panel_max_body_bytes(env: &vm2_core::EnvMap, cfg_max_body_bytes: usize) -> f64 {
    const DEFAULT_128_MIB: f64 = 128.0 * 1024.0 * 1024.0;
    if let Some(raw) = env
        .get("KIN_MAX_BODY")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Ok(v) = raw.parse::<f64>() {
            if v.is_finite() && v > 0.0 {
                return v;
            }
        }
    }
    let cfg_v = cfg_max_body_bytes as f64;
    if cfg_v.is_finite() && cfg_v >= DEFAULT_128_MIB {
        cfg_v
    } else {
        DEFAULT_128_MIB
    }
}

// ----------------------------------------------------------------------------- assembly

/// Inputs of [`build`].
pub struct PanelInputs<'a> {
    pub extension: Option<Arc<dyn vm2_panel::ext::PanelExtension>>,
    pub image_keys: Option<crate::proxy::GatewayDataPlane>,
    pub env: &'a vm2_core::EnvMap,
    pub project_root: PathBuf,
    pub data_dir: PathBuf,
    pub config_root: PathBuf,
    pub public_base_url: Option<String>,
    pub database_url: String,
    pub max_body_bytes: usize,
    pub store: vm2_store::Store,
    pub gateway_store: Arc<GatewayStore>,
    pub slots: Arc<SlotPlane>,
    pub host: Arc<HostPlane>,
    pub engine: Arc<SchedulerEngine>,
    pub role: Arc<RoleCell>,
    pub on_resync: ResyncCallback,
    pub restoring: Arc<AtomicBool>,
    pub routing: Arc<RoutingRuntime>,
    pub routing_doc: Value,
    pub live_routing: Arc<dyn Fn() -> Value + Send + Sync>,
    pub notify: Arc<vm2_panel::notify::NotifyService>,
    pub usage: Arc<vm2_panel::usage::UsageDeps>,
    pub p6r: Arc<P6Runtime>,
    pub policy_store: Arc<PolicyStore>,
    pub gpt_policy: Arc<GptPolicyCache>,
    pub credentials: Arc<HostCredentialsService>,
    pub price_catalog: Arc<PriceCatalog>,
    pub spec_registry: Arc<SpecRegistry>,
    pub client_releases: Option<Arc<crate::cp_wire::client_releases::ClientReleaseTracker>>,
    pub host_memory: Arc<HostMemoryPressure>,
    pub risk: Arc<vm2_risk::writer::RiskWriter>,
    pub distill_factory: Option<vm2_review::distill::DistillRules>,
    pub jev_builtins: Arc<vm2_review::jev::builtins::JevBuiltins>,
    pub jev_runtime: Arc<dyn vm2_panel::p5::JevRuntime>,
    pub jev_models: Arc<dyn vm2_panel::p5::JevModelLister>,
    pub mutations: Arc<dyn vm2_panel::services::MutationObserver>,
    pub gemini_panel: Arc<GeminiPanel>,
    pub gemini_host: Arc<dyn vm2_gemini_admin::host_api::HostApi>,
    pub gemini_terminal: Arc<TerminalBridge>,
    pub gemini_prefs: Option<Arc<vm2_gemini_admin::prefs::SlotPrefs>>,
    pub gemini_shop: Option<Arc<vm2_crag::shop::ShopService>>,
    pub billing: Arc<vm2_panel::billing_stats::BillingStats>,
    pub shop_auth: Arc<dyn vm2_crag::shop::ShopAuth>,
    pub monitors: Arc<crate::cp_wire::monitors::LateMonitors>,
    pub plugins: Arc<crate::cp_wire::plugins::LatePlugins>,
    pub panel_state_slot: Arc<std::sync::OnceLock<PanelState>>,
    pub cp_routes_state: Arc<CpRoutesState>,
    pub sched_events: Arc<vm2_panel::streams::SchedulerEventHub>,
    pub pg_notify_active: bool,
    pub remediation_recovery:
        Option<Arc<dyn vm2_panel::handlers::remediation::RemediationRecoveryHook>>,
}

/// The assembled panel and companion services.
pub struct PanelParts {
    pub state: PanelState,
    pub router: axum::Router,
    pub backup: Arc<vm2_panel::backup::BackupService>,
    pub shop: Option<Arc<vm2_crag::shop::ShopService>>,
}

/// Shared `PanelShopAuth` for both the Claude CRAG shop and the Gemini CRAG shop.
pub fn build_shop_auth(
    env: &vm2_core::EnvMap,
    store: &vm2_store::Store,
) -> Arc<dyn vm2_crag::shop::ShopAuth> {
    let penv = panel_env(env);
    let pool = store.db().pool(vm2_store::pool::PoolRole::Write).clone();
    let pcfg = PanelConfig::from_env(penv.clone());
    let admin = pcfg.admin.clone();
    Arc::new(vm2_panel::p8::wiring::PanelShopAuth {
        users: Arc::new(ShopPgUsers(pool)),
        admin,
        rate: Arc::new(vm2_panel::limits::RateLimiter::new(
            pcfg.rate_capacity,
            pcfg.rate_refill_per_sec,
            None,
        )),
        env: penv,
        clock: Arc::new(|| vm2_jscompat::time::now_millis() as i64),
    })
}

fn build_p8_deps(
    i: &PanelInputs<'_>,
) -> (
    vm2_panel::p8::P8Deps,
    Option<Arc<vm2_crag::shop::ShopService>>,
) {
    let host = &i.host;
    let store = i.slots.vm_store.clone();
    let mut p8 = vm2_panel::p8::P8Deps::new(Arc::new(P8Slots(store.clone())));
    p8.subscription = Some(host.subscription.clone() as Arc<dyn vm2_crag::routes::SubscriptionOps>);
    let get_store = store.clone();
    let list_store = store.clone();
    p8.licenses = Some(Arc::new(vm2_panel::p8::wiring::FsSlotLicenses {
        license: host.license.clone(),
        subscription: host.subscription.clone(),
        get_vm: Arc::new(move |id: &str| get_store.read(id).ok().flatten().map(|o| vm_value(&o))),
        list_vms: Arc::new(move || P8Slots(list_store.clone()).list_all()),
        remote: Some(host.remote_grant.clone() as Arc<dyn vm2_panel::p8::wiring::RemoteGrant>),
    }));
    let token = i
        .env
        .get("GITHUB_TOKEN")
        .or_else(|| i.env.get("VM2API_GITHUB_TOKEN"))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    p8.kernels = Some(vm2_panel::handlers::kernels::KernelDeps::new(Arc::new(
        vm2_panel::p8::wiring::SlotKernelOps {
            lifecycle: i.slots.lifecycle.clone(),
            catalog: host.catalog.clone(),
            trust: host.package.clone(),
            fetch: host.fetch.clone(),
            github_token: token,
            installer: host.installer.clone(),
            official_cc_jobs: host.official_cc_jobs.clone(),
            project_root: host.project_root.clone(),
        },
    )));
    let penv = panel_env(i.env);
    let host_env = vm2_crag::env::HostEnv::system();
    let pool = i.store.db().pool(vm2_store::pool::PoolRole::Write).clone();
    let shop = match vm2_crag::shop::supplier::Supplier::new(
        host.fetch.clone(),
        vm2_crag::shop::supplier::ROOT,
        "",
        &host_env,
    ) {
        Ok(supplier) => Some(vm2_crag::shop::ShopService::new(
            vm2_crag::shop::ShopConfig::crag(
                i.data_dir.clone(),
                i.public_base_url.clone(),
                vm2_panel::p8::wiring::shop_activation_enabled(&penv),
            ),
            host_env,
            vm2_crag::shop::repo::ShopRepo::new(pool),
            supplier,
            host.subscription.clone() as Arc<dyn vm2_crag::shop::ShopSubscription>,
            i.shop_auth.clone(),
        )),
        Err(e) => {
            tracing::warn!(error = %e, "[crag-shop] supplier unavailable; shop routes answer crag_unconfigured");
            None
        }
    };
    p8.shop = shop.clone();
    p8.gemini_shop = i.gemini_shop.clone();
    (p8, shop)
}

/// Assemble the full Rust control-plane `PanelState` + outer Axum router (preserving Gemini and
/// `cp_routes/*` overrides).
pub fn build(i: PanelInputs<'_>) -> PanelParts {
    let write = i.store.db().pool(vm2_store::pool::PoolRole::Write).clone();
    let config = PanelConfig::from_env(panel_env(i.env));
    let dir = Arc::new(SlotRecordsDirectory {
        vm_store: i.slots.vm_store.clone(),
        routing: i.live_routing.clone(),
        store: Some(i.store.clone()),
    });
    let usage = i.usage.clone();

    // Wire real dual-Redis L2 cache metrics into `usage.cache` (`GET /api/panel/database/metrics`).
    usage
        .cache
        .set_metrics_provider(Arc::new(GatewayCacheMetricsProvider {
            cache: Arc::clone(&i.gateway_store.cache),
            pg_notify_active: i.pg_notify_active,
        }));

    // Apply boot-time request-log configuration (`logging.mode` / `KIN_REQUEST_LOG_MODE` / muted).
    apply_boot_logging(i.env, &i.routing_doc, &usage);

    // Online GitHub release & changelog source + Docker Compose one-click self-upgrade.
    let release = Arc::new(ReleaseDeps::new(
        i.project_root.clone(),
        i.project_root.clone(),
        &|k| i.env.get(k).map(str::to_owned),
        GitHubReleaseSource::from_env(i.env, i.project_root.clone()),
    ));

    // P5 BackupService.
    let mut backup_svc =
        vm2_panel::backup::BackupService::new(i.store.clone(), &i.data_dir, i.database_url.clone());
    backup_svc.project_root = Some(i.project_root.clone());
    backup_svc.config_dir = i.routing.path.parent().map(Path::to_path_buf);
    backup_svc.restoring = i.restoring.clone();
    let backup = Arc::new(backup_svc);

    let scope_slots = Arc::new(ScopeSlots {
        vm_store: i.slots.vm_store.clone(),
        state: std::sync::OnceLock::new(),
    });
    let p5 = Arc::new(vm2_panel::p5::P5Deps {
        store: i.store.clone(),
        risk: i.risk.clone(),
        jev_builtins: i.jev_builtins.clone(),
        jev: Some(i.jev_runtime.clone()),
        jev_models: i.jev_models.clone(),
        scope_vms: scope_slots.clone(),
        refusal_env_flag: ["VM2API_REFUSAL_GUARD", "REFUSAL_GUARD", "KIN_REFUSAL_GUARD"]
            .iter()
            .filter_map(|k| i.env.get(k))
            .find(|v| !v.is_empty())
            .map(str::to_owned),
        config_root: i.config_root.clone(),
        backup: Some(backup.clone()),
        routing: Some(i.routing.clone()),
        notify: Some(i.notify.clone()),
        distill_factory: i.distill_factory.clone(),
        evidence: Some(evidence_store(
            &i.data_dir,
            i.env,
            &i.routing_doc,
            Some(Arc::clone(&i.gateway_store.observability)),
            Some(i.live_routing.clone()),
        )),
    });

    let gemini_inventory: Arc<std::sync::OnceLock<Arc<dyn vm2_gemini_admin::host_api::HostApi>>> =
        Arc::new(std::sync::OnceLock::new());
    let _ = gemini_inventory.set(i.gemini_host.clone());
    let migration_registry = vm2_cluster::migration::Migrations::new();
    let p7 = Arc::new(vm2_panel::p7::P7Deps {
        store: i.store.clone(),
        slots: dir.clone(),
        gemini: Arc::new(HostGeminiInventory(gemini_inventory.clone())),
        scheduler: Arc::new(ResyncHooks {
            on_resync: i.on_resync.clone(),
            engine: i.engine.clone(),
            store: i.gateway_store.scheduler_store.clone(),
        }),
        routing: Arc::new(OutboundProfile {
            routing: i.live_routing.clone(),
            spec_registry: i.spec_registry.clone(),
            client_releases: i.client_releases.clone(),
        }),
        proxies: Some(i.slots.proxies.clone()),
        cluster: Some(Arc::new(vm2_panel::handlers::cluster_manager::ManagerApi {
            mgr: i.slots.cluster.clone(),
            images: i.slots.images.clone(),
            local: i.slots.local_status.clone(),
            facts: Arc::new(ClusterFacts {
                images: i.slots.images.clone(),
                allow_tcg: i.slots.allow_tcg,
                host_memory: Some(i.host_memory.clone()),
            }),
            migrations: crate::cp_wire::p6::migrations(
                &i.slots,
                i.engine.clone(),
                i.host.routing.clone(),
                i.host.env.clone(),
                Arc::clone(&migration_registry),
            ),
            // Aligned with PG migration 030 (`created_by`, `created_by_role`).
            creator_columns: true,
        })),
        cluster_cache: Default::default(),
        machines: Some(vm2_cluster::machines::Machines::new(
            i.slots.engine.connector().clone(),
            i.slots.cluster.clone(),
            vm2_panel::config::resolve_public_host(&panel_env(i.env)),
        )),
    });

    // P10 full assembly.
    let mut p10 = vm2_panel::p10::P10Deps::new(&i.config_root);
    if let Some(dp) = &i.image_keys {
        p10.image_keys = Some(Arc::new(dp.clone()));
    }
    p10.routing = Some(i.routing.clone());
    p10.pool_cache = usage.cache.clone();
    p10.slots = Arc::new(FileLegacySlots {
        vm_store: i.slots.vm_store.clone(),
        project_root: i.project_root.clone(),
        routing: i.live_routing.clone(),
        store: Some(i.store.clone()),
    });
    let panel_prices = PanelPrices::shared(
        i.price_catalog.clone(),
        i.store.clone(),
        i.gateway_store.clone(),
        i.env,
    );
    let ksync = kernel_sync(i.slots.vm_store.clone(), i.host.exec_deps.clone());
    let catalog_syncs = Arc::new(GatewayCatalogSyncs {
        policy_store: i.policy_store.clone(),
        slots: i.slots.clone(),
        store: i.store.clone(),
        price_catalog: i.price_catalog.clone(),
        panel_prices: panel_prices.clone(),
        gemini_host: gemini_inventory,
        kernel_sync: ksync.clone(),
        on_change: i.on_resync.clone(),
    });
    p10.models = Some(Arc::new(PanelModelCatalog {
        store: i.policy_store.clone(),
        gpt_policy: i.gpt_policy.clone(),
        routing: Some(i.live_routing.clone()),
        kernel_sync: Some(ksync),
        syncs: Some(catalog_syncs),
        on_change: Some(i.on_resync.clone()),
        engine: i.engine.clone(),
        fleet: i.gateway_store.clone(),
    }));
    p10.accounts = Arc::new(ProcessAccountQuota {
        rt: i.p6r.clone(),
        routing: i.live_routing.clone(),
    });
    p10.scheduler = Arc::new(ProcessSchedulerView {
        engine: i.engine.clone(),
        store: i.store.clone(),
        routing: i.live_routing.clone(),
    });
    p10.scheduler_control = Some(Arc::new(EngineSchedulerControl {
        engine: i.engine.clone(),
        store: i.store.clone(),
        gateway_store: i.gateway_store.clone(),
        role: i.role.clone(),
        vm_store: i.slots.vm_store.clone(),
        routing: i.live_routing.clone(),
        on_resync: i.on_resync.clone(),
    }));
    p10.pool_live = Arc::new(ProcessPoolLive::new(
        i.engine.clone(),
        i.store.clone(),
        i.live_routing.clone(),
        i.gemini_host.clone(),
        i.gemini_prefs.clone(),
        i.on_resync.clone(),
    ));

    // Shared BillingStats for dashboard, usage, Gemini panel, and slot list.
    let billing = i.billing.clone();
    p10.usage_totals = Arc::new(vm2_panel::p10::dashboard::P4Totals {
        usage: usage.clone(),
        billing: Some(Arc::new(vm2_panel::billing_stats::BillingTotals(
            billing.clone(),
        ))),
    });
    let live_inputs = Arc::new(LiveListInputs {
        accounts: p10.accounts.clone(),
        engine: i.engine.clone(),
        store: i.store.clone(),
        facts: std::sync::OnceLock::new(),
        host: Some(i.host.clone()),
        project_root: i.project_root.clone(),
        slots: Some(i.slots.clone()),
    });
    let facts = Arc::new(ProcessDashboardFacts {
        proxies: i.slots.proxies.clone(),
        slots: dir.clone(),
        cluster_nodes: i.slots.proxies.nodes.clone(),
        started: std::time::Instant::now(),
        slot_data: Arc::new(FileSlotData {
            vm_store: i.slots.vm_store.clone(),
            project_root: i.project_root.clone(),
            routing: i.live_routing.clone(),
            store: Some(i.store.clone()),
            live: Some(live_inputs.clone()),
            billing: None,
            tags: Some(i.host.tags.clone()),
            detail: None,
        }),
        host_memory: Some(i.host_memory.clone()),
    });
    let _ = live_inputs.facts.set(Arc::downgrade(&facts));
    p10.facts = facts;
    p10.probe = Arc::new(ProcessUsageProbe { rt: i.p6r.clone() });
    p10.oauth = Arc::new(ProcessOauthWorker { rt: i.p6r.clone() });
    p10.prices = Some(panel_prices);
    p10.persona = Arc::new(PersonaPreviewVars);
    let _ = i.p6r.models.set(i.policy_store.clone());
    let _ = i.p6r.gemini_host.set(i.gemini_host.clone());
    let _ = i.p6r.gemini_panel.set(i.gemini_panel.clone());

    // P6 SlotsService (with full HostPatchRuntime + HostSwitchRuntime + P6Runtime).
    let mut slots_svc = vm2_panel::handlers::slots::SlotsService::new(
        Arc::new(FileSlotData {
            vm_store: i.slots.vm_store.clone(),
            project_root: i.project_root.clone(),
            routing: i.live_routing.clone(),
            store: Some(i.store.clone()),
            live: Some(live_inputs),
            billing: Some(billing.clone()),
            tags: Some(i.host.tags.clone()),
            detail: Some(Arc::new(SlotDetailKernel {
                host: i.host.clone(),
                project_root: i.project_root.clone(),
                darwin_nodes: {
                    let nodes = i.slots.proxies.nodes.clone();
                    Arc::new(move || darwin_node_ids(&nodes.nodes()))
                },
            })),
        }),
        Arc::new(|| vm2_jscompat::time::now_millis() as i64),
    );
    slots_svc.lifecycle = Some(i.slots.lifecycle.clone());
    slots_svc.patch_runtime = Some(Arc::new(HostPatchRuntime {
        host: i.host.clone(),
        slots: i.slots.clone(),
        proxies: i.slots.proxies.clone(),
        store: i.store.clone(),
        policy_store: i.policy_store.clone(),
        gpt_policy: i.gpt_policy.clone(),
        credentials: i.credentials.clone(),
        on_resync: i.on_resync.clone(),
    }));
    slots_svc.switch_runtime = Some(Arc::new(vm2_hostports::execution::HostSwitchRuntime {
        deps: i.host.exec_deps.clone(),
    }));
    i.p6r.attach(&mut slots_svc);
    slots_svc.monitor_runtime = Some(i.monitors.clone());
    // `/specs` user specs and databases: the same directory the create path pins from.
    slots_svc.computer_specs = Some(Arc::new(
        vm2_slot::identity::custom_spec::ComputerSpecStore::new(
            vm2_slot::identity::custom_spec::computer_specs_root(
                &i.slots.identity.project_root,
                &i.slots.identity.env,
            ),
        ),
    ));
    let slots_svc = Arc::new(slots_svc);

    // P8 CRAG subscription, licenses, kernels, and shop (Claude + Gemini).
    let (p8, shop) = build_p8_deps(&i);

    // P2 terminal consoles (slot shell, remote desktop, cluster node shell).
    let consoles = crate::cp_wire::console::consoles(&i.slots, &i.host, Some(i.p6r.clone()));

    let state = PanelStateBuilder::new(
        config,
        Arc::new(PgSettings::new(write.clone())),
        Arc::new(PgUsers::new(write.clone())),
        Arc::new(PgSessions::new(write)),
    )
    .data({
        let mut data = PanelData::new(i.store.clone(), dir);
        data.key_usage = Arc::new(vm2_panel::usage_stats::PgKeyUsage(
            vm2_panel::usage_stats::UsageStats::new(i.store.clone()),
        ));
        data.facts = Arc::new(vm2_panel::slot_usage::LiveOnboardingFacts {
            proxies: i.slots.proxies.clone(),
            slots: data.slots.clone(),
            store: i.store.clone(),
            first_request: Default::default(),
        });
        data.key_inflight = Arc::new(PanelKeyInflight {
            gateway_store: i.gateway_store.clone(),
            live: usage.live.clone(),
        });
        let routing_for_keys = i.live_routing.clone();
        let key_engine = i.engine.clone();
        data.key_snapshot = Some(Arc::new(move || key_engine.config_snapshot().raw.clone()));
        data.live_default_key_concurrency = Some(Arc::new(move || {
            resolve_default_key_concurrency(&routing_for_keys())
        }));
        data
    })
    .ownership(Arc::new(SlotOwnership {
        vm_store: i.slots.vm_store.clone(),
        proxies: i.slots.proxies.clone(),
    }))
    .migrations(Arc::new(crate::cp_wire::p6::VmStoreMigrationGate {
        store: i.slots.vm_store.clone(),
        registry: migration_registry,
    }))
    .usage(usage)
    .managed_keys(Arc::new(DataPlaneManagedKeys(i.gateway_store.clone())))
    .release(release)
    .p5(p5)
    .p7(p7)
    .p8(Arc::new(p8))
    .p10(Arc::new(p10))
    .slots(slots_svc)
    .plugins(i.plugins.clone())
    .scheduler_events(i.sched_events.clone())
    .mutations(i.mutations.clone())
    .ws_attach(Arc::new(vm2_gemini_admin::terminal_ws::GeminiTerminalWs {
        bridge: i.gemini_terminal.clone(),
    }))
    .slot_console(consoles.slot)
    .desktop_console(consoles.desktop)
    .node_console(consoles.node)
    .pool_source(Arc::new(ProcessPoolSeats::new(
        i.engine.clone(),
        i.live_routing.clone(),
        Some(i.slots.proxies.clone()),
    )))
    .visible_slots(Arc::new(OwnedSlots {
        vm_store: i.slots.vm_store.clone(),
    }));
    let state = match i.extension {
        Some(ext) => state.extension(ext),
        None => state,
    };
    let state = match i.remediation_recovery {
        Some(hook) => state.remediation_recovery(hook),
        None => state,
    }
    .build();
    let _ = scope_slots.state.set(state.clone());
    let _ = i.panel_state_slot.set(state.clone());

    // Keep Gemini + outer `cp_routes/*` overrides intact (PR #4293 / #4294 / #4288 / Integration v1).
    let mut extra_routes = gemini_axum_routes::handlers();
    extra_routes.extend(gemini_axum_routes::crag_handlers());
    extra_routes.extend(crate::cp_routes::all_extra_routes());
    let gemini_ext = i.gemini_panel.clone();
    let cp_ext = i.cp_routes_state.clone();
    let router = vm2_panel::app::panel_app_with(state.clone(), extra_routes, move |r| {
        r.layer(axum::Extension(gemini_ext))
            .layer(axum::Extension(cp_ext))
    });

    PanelParts {
        state,
        router,
        backup,
        shop,
    }
}

#[cfg(test)]
mod quota_tests {
    use super::*;
    use scheduler_core::node_state::CodexPanelSample;
    use vm2_panel::handlers::slots::{
        ListInputs,
        billing::account_windows_for_billing,
        detail::{DetailFacts, build_vm_detail},
        summary::summarize_vm,
    };

    #[test]
    fn codex_list_detail_and_billing_use_the_same_runtime_windows() {
        let now = 1_800_000_000_000.0;
        let mut raw = json!({"id":"vm-02", "platform":"openai", "codex":{
            "has_access":true, "usage":{"updated_at":now - 500.0, "windows":[
                {"id":"5h","used_percent":87}, {"id":"7d","used_percent":31,"reset_at":"2027-01-17T00:00:00Z"}
            ]}
        }});
        let sample = |at| CodexPanelSample {
            used: Some((1.0, at)),
            reset: Some((now as u64 + 3600000, at)),
            used_pending: true,
            reset_pending: true,
        };
        apply_codex_samples(
            &mut raw,
            [sample(now as u64), sample(now as u64 - 1000)],
            now,
        );
        let listed = summarize_vm(&raw, now);
        let accounts = [
            json!({"account_id":"vm-02", "vm_id":"vm-02", "unified":{"headers":{"5h":{"utilization":0.75, "reset":"2027-01-18T00:00:00Z"}}}}),
        ];
        let windows = account_windows_for_billing(&accounts, std::slice::from_ref(&listed), now);
        let inputs = ListInputs {
            account_snapshot: Some(json!({"accounts":accounts})),
            ..Default::default()
        };
        let detail = build_vm_detail(
            "vm-02",
            Some(&raw),
            &[],
            &inputs,
            &DetailFacts::default(),
            "admin",
            None,
            true,
            now,
        )
        .unwrap();
        for vm in [&listed, &detail["data"]["vm"], &detail["data"]["account"]] {
            assert_eq!(vm["utilization_5h"], 0.01);
            assert_eq!(vm["utilization_7d"], 0.31);
            assert_eq!(vm["reset_5h"], windows[0]["reset_5h"]);
            assert_eq!(vm["reset_7d"], windows[0]["reset_7d"]);
        }
    }

    #[test]
    fn apply_codex_samples_weekly_only_does_not_fabricate_5h_window_minutes() {
        let now = 1_800_000_000_000.0;
        let reset_7d_ms = now as u64 + 5 * 86_400_000;
        let mut raw = json!({
            "id": "vm-weekly",
            "platform": "openai",
            "codex": {
                "has_access": true,
                "usage": {
                    "updated_at": now - 5_000.0,
                    "windows": [
                        {"id": "7d", "used_percent": 12, "window_minutes": 10080, "reset_at": "2027-01-17T00:00:00Z"}
                    ]
                }
            }
        });
        let sample_7d = CodexPanelSample {
            used: Some((19.0, now as u64)),
            reset: Some((reset_7d_ms, now as u64)),
            used_pending: true,
            reset_pending: true,
        };
        apply_codex_samples(&mut raw, [CodexPanelSample::default(), sample_7d], now);

        let usage = &raw["codex"]["usage"];
        let windows = usage["windows"].as_array().expect("windows array");
        assert_eq!(windows.len(), 1, "weekly-only must keep only 7d window");
        assert_eq!(windows[0]["id"], json!("7d"));
        assert_eq!(windows[0]["used_percent"], json!(19));
        assert_eq!(windows[0]["window_minutes"], json!(10080));
        assert_eq!(usage["limits"]["window_5h_minutes"], Value::Null);
        assert_eq!(usage["limits"]["used_5h_percent"], Value::Null);
        assert_eq!(usage["limits"]["reset_5h_at"], Value::Null);
        assert_eq!(usage["limits"]["window_7d_minutes"], json!(10080));
        assert_eq!(usage["limits"]["used_7d_percent"], json!(19));

        let listed = summarize_vm(&raw, now);
        assert_eq!(listed["utilization_5h"], Value::Null);
        assert_eq!(listed["utilization_7d"], json!(0.19));
        assert_eq!(
            listed["codex_usage"]["windows"].as_array().unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn pg_codex_slot_runtime_list_by_ids_matches_per_slot_reads() {
        let Some(base_url) = gateway_store::test_pg_url() else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        let schema = format!(
            "codex_rt_{}_{}",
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
            vm2_store::pool::Db::from_pool(pool),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let repo = store.codex_slot_runtime();
        for i in 0..5 {
            let _ = repo
                .upsert(
                    &vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord {
                        vm_id: format!("codex-{i}"),
                        email: Some(format!("c{i}@example.com")),
                        used_5h_pct: Some(f64::from(i) * 10.0),
                        extra: json!({ "seq": i }),
                        updated_at: "2026-12-18T10:00:00.000Z".into(),
                        ..Default::default()
                    },
                    &scheduler_proto::CodexGrant {
                        account_key: format!("codex_vm:codex-{i}").into(),
                        version: None,
                    },
                )
                .await
                .expect("upsert")
                .publish(store.cache().as_ref());
        }
        // Padded, duplicated, blank and unknown ids are all tolerated.
        let ids: Vec<String> = [
            " codex-1 ",
            "codex-3",
            "codex-3",
            "",
            "codex-missing",
            "codex-4",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let batch = repo.list_by_ids(&ids).await.expect("list_by_ids");
        let mut keys: Vec<&String> = batch.keys().collect();
        keys.sort();
        assert_eq!(keys, ["codex-1", "codex-3", "codex-4"]);
        for id in ["codex-1", "codex-3", "codex-4"] {
            let one = repo.get(id).await.expect("get").expect("row");
            assert_eq!(
                serde_json::to_value(&batch[id]).unwrap(),
                serde_json::to_value(&one).unwrap(),
                "{id}"
            );
        }
        assert!(repo.list_by_ids(&[]).await.expect("empty").is_empty());
        admin
            .get()
            .await
            .expect("admin conn")
            .batch_execute(&format!("DROP SCHEMA \"{schema}\" CASCADE"))
            .await
            .ok();
    }
}

#[cfg(test)]
mod openai_degradation_view_tests {
    use super::*;
    use vm2_monitors::openai_degraded::ScheduleContext;
    use vm2_store::repos::plugins::{PluginRecord, PluginSlotStateRecord};

    #[test]
    fn codex_rows_get_schedule_views_and_claude_rows_get_none() {
        let now = 1_800_000_000_000_i64;
        let plugin = PluginRecord {
            id: "openai-degraded".into(),
            enabled: true,
            config: json!({ "interval_sec": 300 }),
            last_run_at: Some(vm2_slot::util::iso_from_ms(now - 60_000)),
            ..Default::default()
        };
        let sched = ScheduleContext::from_record(Some(&plugin), now);
        let records = vec![
            json!({ "id": "vm-c-new", "platform": "openai", "status": "running", "codex": {} }),
            json!({ "id": "vm-c-res", "platform": "openai", "status": "running", "codex": {} }),
            json!({ "id": "vm-c-ok", "platform": "openai", "status": "running", "codex": {} }),
            json!({ "id": "vm-a-1", "platform": "anthropic", "status": "running" }),
        ];
        let mut states = HashMap::new();
        states.insert(
            "vm-c-res".to_owned(),
            PluginSlotStateRecord {
                vm_id: "vm-c-res".into(),
                status: "normal".into(),
                consecutive_degraded: 0,
                restricted: true,
                ..Default::default()
            },
        );
        states.insert(
            "vm-c-ok".to_owned(),
            PluginSlotStateRecord {
                vm_id: "vm-c-ok".into(),
                status: "normal".into(),
                ..Default::default()
            },
        );
        // A state row for a Claude slot must never surface on it.
        states.insert(
            "vm-a-1".to_owned(),
            PluginSlotStateRecord {
                vm_id: "vm-a-1".into(),
                status: "degraded".into(),
                ..Default::default()
            },
        );

        let views = openai_degradation_views(&records, &states, &sched);
        assert!(!views.contains_key("vm-a-1"));
        assert_eq!(views.len(), 3);

        let next = json!(vm2_slot::util::iso_from_ms(now + 240_000));
        let new = &views["vm-c-new"];
        assert_eq!(new["status"], "unknown");
        assert_eq!(new["scheduled_eligible"], true);
        assert_eq!(new["next_scheduled_probe_at"], next);

        let res = &views["vm-c-res"];
        assert_eq!(res["restricted"], true);
        assert_eq!(res["image_key_available"], true);
        assert_eq!(res["scheduled_eligible"], true);
        assert_eq!(res["degraded_threshold"], 3);

        let ok = &views["vm-c-ok"];
        assert_eq!(ok["scheduled_eligible"], false);
        assert_eq!(ok["next_scheduled_probe_at"], Value::Null);
    }
}
