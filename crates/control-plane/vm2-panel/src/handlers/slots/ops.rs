//! The remaining single-slot and slot-collection routes whose logic is route-level (validation,
//! tenant filters, record writes on the slot queue, response shapes) over live services that sit
//! behind [`SlotOpsRuntime`] (vm2d glue: request log, monitors, store adapters, the slot exec).
//!
//! * `GET|PUT|PATCH /afo/mode`, `GET /suppliers`, `PUT|PATCH /vms/:id/supplier`,
//!   `POST /vms/:id/restart` (afo/integration-ext.mjs:504-690)
//! * `POST /vms/:id/warmup`, `/warmup/graduate` (panel-routes.mjs:7081 / :7119)
//! * `GET|PUT|DELETE /vms/:id/test-schedule`, `GET|PUT /test-schedule/default`,
//!   `POST /test-schedule/sync` (:1582-1700)
//! * `GET /credentials/lifecycles`, `/credentials/lifecycles/events` (:5238 / :5336)
//! * `GET /vms/:id/health` (:8247), `GET /vms/:id/diagnose` (:9726), `POST /vms/:id/exit-probe` (:7157),
//!   `POST /vms/:id/credentials/sync` (:6218), `POST /vms/:id/collect-identity` (:6289),
//!   `POST /vms/:id/usage/query` (:7053), `POST /vms/:id/probe` (:7139), `POST /probe` (:10724),
//!   `POST /vms/:id/claude-reset/{query,redeem}` (:7181 / :7187), `GET /test-models` (:7313),
//!   `GET|POST /health-probe`, `GET|POST /usage-probe` (:10739-10810),
//!   `GET /lifecycle/reconcile` (slot-inventory-runner.mjs:74),
//!   `POST /vms/:id/reconcile-fingerprint` (:8223), `POST /vms/pool-policy` (:6086),
//!   `GET /vms/create-options` (:5481)

use super::js::{or_null, string_or_empty, trim, truthy};
use super::lifecycle::{attach_supplier, no_lifecycle, public_vm_boot_view};
use super::list::{query_param, service, unavailable};
use super::summary::{normalize_owner, summarize_vm};
use crate::acl::PanelRole;
use crate::auth::AuthContext;
use crate::body::{read_json_body, read_json_body_or_empty};
use crate::handlers::RequestMeta;
use crate::response::json;
use crate::state::PanelState;
use async_trait::async_trait;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::lifecycle::{SlotCmd, SlotLifecycle, StepError};
use vm2_slot::vm_file::{Patch, is_valid_vm_id};
use vm2_store::repos::credential_lifecycles::LifecycleScope;

/// A service answer `{ status, body }` (Node's `{ status, body }` results and thrown typed errors).
#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    pub status: u16,
    pub body: Value,
}

impl Answer {
    pub fn ok(body: Value) -> Self {
        Self { status: 200, body }
    }
}

/// Typed service error (`VmTestScheduleError`, `afoBackendModeStore.updateConfig` throws, ...).
#[derive(Clone, Debug, PartialEq)]
pub struct OpsError {
    pub status: u16,
    pub code: String,
    pub message: String,
}

/// Live services behind the routes of this module (vm2d glue). Every method has the Node call it
/// stands for; record reads and writes stay in the panel (slot queue + vm2-slot store).
#[async_trait]
pub trait SlotOpsRuntime: Send + Sync {
    /// Routing config (`ctx.routingConfig`).
    fn routing(&self) -> Value;
    /// `afoBackendModeStore.getView()`.
    fn afo_view(&self) -> Value;
    /// `afoBackendModeStore.getConfig()`.
    fn afo_config(&self) -> Value;
    /// `afoBackendModeStore.updateConfig(body)` → the new view.
    fn afo_update(&self, body: &Value) -> Result<Value, OpsError>;
    /// `supplierTagStore.mapFor(kind)` (`vm` / `gemini`), sanitized tags.
    fn supplier_tags(&self, kind: &str) -> Vec<(String, Value)>;
    /// `listGeminiEnvs()` (environments with `id` and an optional `supplier`).
    async fn gemini_envs(&self) -> Vec<Value>;
    /// API endpoints (`id`, `name`, `kind`, `protocol`) for `GET /api/panel/suppliers`.
    async fn api_endpoints(&self) -> Vec<Value> {
        Vec::new()
    }
    /// `supplierTagStore.applyFromBody('vm', id, body, opts)` → the stored tag or `null`.
    fn supplier_apply(
        &self,
        vm_id: &str,
        body: &Value,
        fallback_owner: Option<&str>,
        default_source: &str,
    ) -> Result<Option<Value>, OpsError>;
    /// `supplierTagStore.get('vm', id)`.
    fn supplier_tag(&self, vm_id: &str) -> Option<Value>;
    /// `panelUsers.getById(id)` exists.
    fn user_exists(&self, id: &str) -> bool;
    /// `successCountSince(db, id, since)`.
    fn success_count_since(&self, vm_id: &str, since: Option<&str>) -> f64;
    /// `accountQuota.setMaxRpmForVm(id, rpm, { override: true })`.
    fn set_max_rpm_for_vm(&self, vm_id: &str, rpm: f64);
    /// `notifySchedulerConfigChanged(reason)` (`schedulerRuntime.syncConfigNow`).
    fn scheduler_config_changed(&self, reason: &str);
    fn codex_degraded(&self, vm_id: &str) -> bool;
    /// `applyVmConcurrency` / `applyVmRpm` account sync (`accountQuota.setMaxConcurrency` when
    /// `concurrency`, `setMaxRpm` when `rpm`) for the slot record just written.
    fn account_limits(&self, vm: &Value, concurrency: bool, rpm: bool);
    /// The test-schedule store (`ctx.vmTestSchedule`).
    fn test_schedule_get(&self, vm_id: &str) -> Value;
    fn test_schedule_save(&self, vm_id: &str, body: &Value) -> Result<Value, OpsError>;
    fn test_schedule_remove(&self, vm_id: &str);
    fn test_schedule_default(&self) -> Value;
    fn test_schedule_save_default(&self, schedule: &Value) -> Result<Value, OpsError>;
    fn test_schedule_clear_default(&self);
    fn test_schedule_sync(&self, body: &Value) -> Result<Value, OpsError>;
    /// Current VM IDs and raw Gemini environment IDs for this tenant.
    async fn lifecycle_slots(&self, owner: &str) -> Option<(Vec<String>, Vec<String>)>;
    /// `lifecycleTracker.queryLifecyclesWithSummaryAsync` (`with_summary`) / `listLifecyclesAsync`;
    /// `None` = no tracker.
    async fn lifecycles(
        &self,
        filters: &Value,
        scope: &LifecycleScope,
        with_summary: bool,
    ) -> Option<Value>;
    /// `lifecycleTracker.getUsageHistoryBackfill()`.
    fn usage_history(&self) -> Option<Value>;
    /// `lifecycleTracker.queryEventsAsync(filters)`; `None` = no tracker.
    async fn lifecycle_events(&self, filters: &Value, scope: &LifecycleScope) -> Option<Value>;
    /// `requestLog.healthBuckets(...)` / `topErrors(...)`; `None` = request log unavailable.
    fn health(
        &self,
        vm_id: &str,
        now: i64,
        slots: u32,
        slot_min: u32,
        since: &str,
    ) -> Option<(Value, Value)>;
    /// `diagnoseSlotServices(vm, { internal })`.
    async fn diagnose(&self, vm: &Value, internal: bool) -> Value;
    /// `probeVmExitGeo(vm)` → `{ ok, code?, error?, ... }`.
    async fn exit_probe(&self, vm: &Value) -> Value;
    /// `syncClaudeClientCredentials(slotExec(vm))` → `Ok(())` / `Err(answer)`.
    async fn credentials_sync(&self, vm: &Value) -> Result<(), Answer>;
    /// `collectSlotIdentity(project, vm)` → `{ ok, error?, code?, ... }`.
    async fn collect_identity(&self, vm: &Value) -> Value;
    /// `queryActiveUsage({ vm, forceReconcile })`.
    async fn usage_query(&self, vm: Option<&Value>, force_reconcile: bool) -> Answer;
    /// `panel.buildProbeOne({ id, hop: true, force: true })` (`status` set → error answer).
    async fn probe_one(&self, vm_id: &str) -> Answer;
    /// `panel.buildProbeAll({ hop, force })`.
    async fn probe_all(&self, hop: &Value, force: &Value) -> Value;
    /// `panel.buildClaudeResetQuery({ id })`.
    async fn claude_reset_query(&self, vm_id: &str) -> Answer;
    /// `panel.buildClaudeResetRedeem({ id, idempotencyKey, card })`.
    async fn claude_reset_redeem(
        &self,
        vm_id: &str,
        idempotency_key: Option<&str>,
        card: &Value,
    ) -> Answer;
    /// `resolveTestModels({ vmId, platform, refresh })`.
    async fn test_models(&self, vm_id: &str, platform: &str, refresh: bool) -> Value;
    /// `ctx.healthMonitor.getConfig()` / `getSnapshot()` / `getSnapshots()` (`None` = no monitor).
    fn health_monitor_config(&self) -> Option<Value>;
    fn health_monitor_snapshot(&self) -> Option<Value>;
    fn health_monitor_snapshots(&self) -> Option<Value>;
    /// `ctx.healthMonitor.runRealProbe({ platform, model? })`.
    async fn health_monitor_run(&self, platform: &str, model: Option<&str>) -> Value;
    /// `{ anthropic, openai, google }` = `listPlatformCatalogModels(...)` (google with the Gemini catalog).
    async fn platform_catalog(&self) -> Value;
    /// `ctx.usageProbeMonitor.getConfig()` / `getSnapshot()` / `runOnce()`.
    fn usage_monitor_config(&self) -> Option<Value>;
    fn usage_monitor_snapshot(&self) -> Option<Value>;
    async fn usage_monitor_run(&self) -> Value;
    /// Slot inventory runner: `(last_report, running, last_error)`; `start()` on `?run=1`.
    fn inventory(&self) -> (Option<Value>, bool, Value);
    fn inventory_start(&self);
    /// `applyOfficialFingerprintToVm(vmPath, officialCcHome)` → `{ wrote, ... }` (record write included).
    async fn reconcile_fingerprint(&self, vm_id: &str) -> Value;
    /// `GET /vms/create-options` live parts: `probeLocalKvm`, `crag_supported`, `crag_debian13_kvm_ready`.
    async fn create_options(&self) -> Value;
    /// `runVmTestChat({ vmId, model, prompt, max_tokens, reasoning_effort, timeoutMs, nodePenalty })`
    /// (the loopback request through the public gateway) → its result object.
    async fn test_chat(&self, vm_id: &str, args: &Value) -> Value;
    /// `runVmCountTokensLoopback({ vmId, body, timeoutMs })` → `{ ok, status, body, via }`.
    async fn count_tokens(&self, vm_id: &str, body: &Value, timeout_ms: f64) -> Value;
    /// `slotDesktopStatus(vm)` → `Ok(status)` / `Err(message)`.
    async fn desktop_status(&self, vm: &Value) -> Result<Value, String>;
    /// `setSlotDesktopEnabled(project, id, enabled)` → `{ ok, enabled?, state?, status?, code?, message? }`.
    async fn desktop_set(&self, vm_id: &str, enabled: bool) -> Value;
}

// ---------------------------------------------------------------------------- helpers

fn seg4(p: &str) -> String {
    p.split('/').nth(4).unwrap_or("").to_owned()
}

fn obj_value(o: &JsObject) -> Value {
    to_serde(&JsValue::Object(o.clone()))
}

fn st(s: u16) -> StatusCode {
    StatusCode::from_u16(s).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

fn reply(a: Answer) -> Response {
    json(st(a.status), &a.body)
}

fn ok(data: Value) -> Response {
    json(StatusCode::OK, &json!({ "ok": true, "data": data }))
}

fn err(status: u16, code: &str, message: &str) -> Response {
    json(
        st(status),
        &json!({ "ok": false, "error": { "code": code, "message": message } }),
    )
}

fn msg(status: u16, message: &str) -> Response {
    json(
        st(status),
        &json!({ "ok": false, "error": { "message": message } }),
    )
}

fn ops_err(e: &OpsError) -> Response {
    err(e.status, &e.code, &e.message)
}

/// S9c: the services behind the test-schedule and health-probe routes (vm2-monitors in vm2d). The
/// method contracts are the same as the matching [`SlotOpsRuntime`] methods.
#[async_trait]
pub trait MonitorRuntime: Send + Sync {
    fn routing(&self) -> Value;
    fn test_schedule_get(&self, vm_id: &str) -> Value;
    fn test_schedule_save(&self, vm_id: &str, body: &Value) -> Result<Value, OpsError>;
    fn test_schedule_remove(&self, vm_id: &str);
    fn test_schedule_default(&self) -> Value;
    fn test_schedule_save_default(&self, schedule: &Value) -> Result<Value, OpsError>;
    fn test_schedule_clear_default(&self);
    fn test_schedule_sync(&self, body: &Value) -> Result<Value, OpsError>;
    fn health_monitor_config(&self) -> Option<Value>;
    fn health_monitor_snapshot(&self) -> Option<Value>;
    fn health_monitor_snapshots(&self) -> Option<Value>;
    async fn health_monitor_run(&self, platform: &str, model: Option<&str>) -> Value;
    async fn platform_catalog(&self) -> Value;
}

/// Either the S9c monitors or the general ops runtime (tests / older wiring).
enum MonitorRt {
    Monitors(Arc<dyn MonitorRuntime>),
    Ops(Arc<dyn SlotOpsRuntime>),
}

impl MonitorRt {
    fn routing(&self) -> Value {
        match self {
            Self::Monitors(m) => m.routing(),
            Self::Ops(o) => o.routing(),
        }
    }
    fn test_schedule_get(&self, id: &str) -> Value {
        match self {
            Self::Monitors(m) => m.test_schedule_get(id),
            Self::Ops(o) => o.test_schedule_get(id),
        }
    }
    fn test_schedule_save(&self, id: &str, body: &Value) -> Result<Value, OpsError> {
        match self {
            Self::Monitors(m) => m.test_schedule_save(id, body),
            Self::Ops(o) => o.test_schedule_save(id, body),
        }
    }
    fn test_schedule_remove(&self, id: &str) {
        match self {
            Self::Monitors(m) => m.test_schedule_remove(id),
            Self::Ops(o) => o.test_schedule_remove(id),
        }
    }
    fn test_schedule_default(&self) -> Value {
        match self {
            Self::Monitors(m) => m.test_schedule_default(),
            Self::Ops(o) => o.test_schedule_default(),
        }
    }
    fn test_schedule_save_default(&self, s: &Value) -> Result<Value, OpsError> {
        match self {
            Self::Monitors(m) => m.test_schedule_save_default(s),
            Self::Ops(o) => o.test_schedule_save_default(s),
        }
    }
    fn test_schedule_clear_default(&self) {
        match self {
            Self::Monitors(m) => m.test_schedule_clear_default(),
            Self::Ops(o) => o.test_schedule_clear_default(),
        }
    }
    fn test_schedule_sync(&self, body: &Value) -> Result<Value, OpsError> {
        match self {
            Self::Monitors(m) => m.test_schedule_sync(body),
            Self::Ops(o) => o.test_schedule_sync(body),
        }
    }
    fn health_monitor_config(&self) -> Option<Value> {
        match self {
            Self::Monitors(m) => m.health_monitor_config(),
            Self::Ops(o) => o.health_monitor_config(),
        }
    }
    fn health_monitor_snapshot(&self) -> Option<Value> {
        match self {
            Self::Monitors(m) => m.health_monitor_snapshot(),
            Self::Ops(o) => o.health_monitor_snapshot(),
        }
    }
    fn health_monitor_snapshots(&self) -> Option<Value> {
        match self {
            Self::Monitors(m) => m.health_monitor_snapshots(),
            Self::Ops(o) => o.health_monitor_snapshots(),
        }
    }
    async fn health_monitor_run(&self, platform: &str, model: Option<&str>) -> Value {
        match self {
            Self::Monitors(m) => m.health_monitor_run(platform, model).await,
            Self::Ops(o) => o.health_monitor_run(platform, model).await,
        }
    }
    async fn platform_catalog(&self) -> Value {
        match self {
            Self::Monitors(m) => m.platform_catalog().await,
            Self::Ops(o) => o.platform_catalog().await,
        }
    }
}

fn monitor_rt(state: &PanelState) -> Result<MonitorRt, Response> {
    if let Some(m) = service(state).and_then(|s| s.monitor_runtime.clone()) {
        return Ok(MonitorRt::Monitors(m));
    }
    runtime(state).map(MonitorRt::Ops)
}

fn runtime(state: &PanelState) -> Result<Arc<dyn SlotOpsRuntime>, Response> {
    let svc = service(state).ok_or_else(unavailable)?;
    svc.ops_runtime.clone().ok_or_else(|| {
        json(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "ok": false, "error": { "code": "slot_ops_unavailable", "message": "slot ops runtime not configured" } }),
        )
    })
}

fn lifecycle(state: &PanelState) -> Result<Arc<SlotLifecycle>, Response> {
    let svc = service(state).ok_or_else(unavailable)?;
    svc.lifecycle.clone().ok_or_else(no_lifecycle)
}

fn read_vm(lc: &SlotLifecycle, id: &str) -> Option<Value> {
    lc.deps.store.read(id).ok().flatten().map(|o| obj_value(&o))
}

fn now_ms(state: &PanelState) -> i64 {
    service(state).map(|s| (s.clock)()).unwrap_or(0)
}

fn is_codex(vm: &Value) -> bool {
    vm2_slot::kind::is_codex_vm(&from_serde(vm))
}

fn invalid_vm_id() -> Response {
    err(400, "invalid_vm_id", "invalid vm id")
}

/// `readBody(req, max)` with Node's `{ code: e.code || 'invalid_request', message }` 400 answer.
async fn body_or_400(body: Body, max: usize) -> Result<Value, Response> {
    read_json_body(body, max).await.map_err(|e| {
        let code = e.body["error"]["code"]
            .as_str()
            .unwrap_or("invalid_request")
            .to_owned();
        let message = e.body["error"]["message"]
            .as_str()
            .unwrap_or("invalid JSON body")
            .to_owned();
        err(400, &code, &message)
    })
}

fn is_plain_object(v: &Value) -> bool {
    v.is_object()
}

fn exec_busy(e: &dyn std::fmt::Display) -> Response {
    err(409, "migration_busy", &e.to_string())
}

// ---------------------------------------------------------------------------- AFO mode / suppliers

/// `GET /api/panel/afo/mode`.
pub async fn afo_mode_get(State(state): State<PanelState>) -> Response {
    match runtime(&state) {
        Ok(rt) => json(
            StatusCode::OK,
            &json!({ "ok": true, "data": rt.afo_view() }),
        ),
        Err(r) => r,
    }
}

/// `PUT|PATCH /api/panel/afo/mode`.
pub async fn afo_mode_put(State(state): State<PanelState>, body: Body) -> Response {
    let rt = match runtime(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let body = read_json_body(body, 16 * 1024).await.ok();
    let Some(body) = body.filter(is_plain_object) else {
        return err(400, "invalid_json", "Request body must be a JSON object");
    };
    match rt.afo_update(&body) {
        Ok(v) => json(StatusCode::OK, &json!({ "ok": true, "data": v })),
        Err(e) => ops_err(&e),
    }
}

/// `supplierTagStore.aggregateCatalog({ vms, geminiEnvs, apiEndpoints })`.
pub fn aggregate_catalog(
    vms: &[Value],
    vm_tags: &[(String, Value)],
    gemini_envs: &[Value],
    gemini_tags: &[(String, Value)],
) -> Vec<Value> {
    aggregate_catalog_with_endpoints(vms, vm_tags, gemini_envs, gemini_tags, &[], &[])
}

/// `supplierTagStore.aggregateCatalog({ vms, geminiEnvs, apiEndpoints })` including API endpoints.
pub fn aggregate_catalog_with_endpoints(
    vms: &[Value],
    vm_tags: &[(String, Value)],
    gemini_envs: &[Value],
    gemini_tags: &[(String, Value)],
    api_endpoints: &[Value],
    endpoint_tags: &[(String, Value)],
) -> Vec<Value> {
    let mut rows: Vec<Map<String, Value>> = Vec::new();
    let lookup = |tags: &[(String, Value)], id: &str| -> Option<Value> {
        tags.iter().find(|(k, _)| k == id).map(|(_, v)| v.clone())
    };
    let ensure = |tag: &Value, rows: &mut Vec<Map<String, Value>>| -> usize {
        let sid = tag.get("supplier_id").cloned().unwrap_or(Value::Null);
        if let Some(i) = rows.iter().position(|r| r.get("supplier_id") == Some(&sid)) {
            let row = &mut rows[i];
            let name = tag.get("supplier_name").filter(|v| truthy(Some(v)));
            if !truthy(row.get("supplier_name")) {
                if let Some(n) = name {
                    row.insert("supplier_name".into(), n.clone());
                    row.insert("name".into(), n.clone());
                }
            }
            for k in ["supplier_email", "supplier_tier"] {
                if !truthy(row.get(k)) {
                    if let Some(v) = tag.get(k).filter(|v| truthy(Some(v))) {
                        row.insert(k.into(), v.clone());
                    }
                }
            }
            if let Some(Value::String(u)) = tag.get("updated_at").filter(|v| truthy(Some(v))) {
                let newer = match row.get("updated_at") {
                    Some(Value::String(cur)) if !cur.is_empty() => u.as_str() > cur.as_str(),
                    _ => true,
                };
                if newer {
                    row.insert("updated_at".into(), Value::String(u.clone()));
                }
            }
            return i;
        }
        let name = or_null(&[tag.get("supplier_name")]);
        let mut row = Map::new();
        row.insert("supplier_id".into(), sid.clone());
        row.insert("id".into(), sid);
        row.insert("supplier_name".into(), name.clone());
        row.insert("name".into(), name);
        row.insert(
            "supplier_email".into(),
            or_null(&[tag.get("supplier_email")]),
        );
        row.insert("supplier_tier".into(), or_null(&[tag.get("supplier_tier")]));
        row.insert(
            "external_source".into(),
            tag.get("external_source")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(json!("manual")),
        );
        for k in [
            "vm_count",
            "gemini_count",
            "gemini_env_count",
            "endpoint_count",
            "total_count",
        ] {
            row.insert(k.into(), json!(0));
        }
        row.insert("updated_at".into(), or_null(&[tag.get("updated_at")]));
        rows.push(row);
        rows.len() - 1
    };
    let bump = |row: &mut Map<String, Value>, keys: &[&str]| {
        for k in keys {
            let n = row.get(*k).and_then(Value::as_f64).unwrap_or(0.0) + 1.0;
            row.insert((*k).into(), super::js::num(n));
        }
    };
    for vm in vms {
        let Some(id) = vm.get("id").filter(|v| truthy(Some(v))) else {
            continue;
        };
        let id = super::js::string(Some(id));
        let tag =
            super::view::sanitize_stored_tag(vm.get("supplier")).or_else(|| lookup(vm_tags, &id));
        let Some(tag) = tag else { continue };
        let i = ensure(&tag, &mut rows);
        bump(&mut rows[i], &["vm_count", "total_count"]);
    }
    for env in gemini_envs {
        let Some(id) = env.get("id").filter(|v| truthy(Some(v))) else {
            continue;
        };
        let id = super::js::string(Some(id));
        let tag = super::view::sanitize_stored_tag(env.get("supplier"))
            .or_else(|| lookup(gemini_tags, &id));
        let Some(tag) = tag else { continue };
        let i = ensure(&tag, &mut rows);
        bump(
            &mut rows[i],
            &["gemini_count", "gemini_env_count", "total_count"],
        );
    }
    for ep in api_endpoints {
        let Some(id) = ep.get("id").filter(|v| truthy(Some(v))) else {
            continue;
        };
        let id = super::js::string(Some(id));
        let tag = super::view::sanitize_stored_tag(ep.get("supplier"))
            .or_else(|| lookup(endpoint_tags, &id));
        let Some(tag) = tag else { continue };
        let i = ensure(&tag, &mut rows);
        bump(&mut rows[i], &["endpoint_count", "total_count"]);
    }
    let label = |r: &Map<String, Value>| {
        let n = r.get("supplier_name").filter(|v| truthy(Some(v)));
        super::js::string(n.or(r.get("supplier_id")))
    };
    rows.sort_by(|a, b| {
        let (ta, tb) = (
            a.get("total_count").and_then(Value::as_f64).unwrap_or(0.0),
            b.get("total_count").and_then(Value::as_f64).unwrap_or(0.0),
        );
        if ta != tb {
            return tb.partial_cmp(&ta).unwrap_or(std::cmp::Ordering::Equal);
        }
        locale_compare(&label(a), &label(b))
    });
    rows.into_iter().map(Value::Object).collect()
}

/// `String#localeCompare` approximation (ICU root): case-insensitive first, lower before upper.
fn locale_compare(a: &str, b: &str) -> std::cmp::Ordering {
    let la = a.to_lowercase();
    let lb = b.to_lowercase();
    la.cmp(&lb).then_with(|| b.cmp(a))
}

/// The endpoint tags can fill in fields on a VM supplier with the same ID. Authorize the
/// source before polling either lookup, since a merged row no longer tracks field provenance.
async fn supplier_endpoints(
    delegated: bool,
    permissions: Option<Extension<crate::app::IntegrationPermissions>>,
    load: impl Future<Output = (Vec<Value>, Vec<(String, Value)>)>,
) -> (Vec<Value>, Vec<(String, Value)>) {
    if delegated && !permissions.is_some_and(|p| p.read_endpoints) {
        return (Vec::new(), Vec::new());
    }
    load.await
}

/// `GET /api/panel/suppliers`.
pub async fn suppliers(
    State(state): State<PanelState>,
    delegated: Option<Extension<crate::app::IntegrationDelegated>>,
    permissions: Option<Extension<crate::app::IntegrationPermissions>>,
) -> Response {
    let rt = match runtime(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let svc = match service(&state) {
        Some(s) => s,
        None => return unavailable(),
    };
    let now = (svc.clock)() as f64;
    let (records, complete) = svc.data.records_snapshot().await;
    if !complete && delegated.is_some() {
        return unavailable();
    }
    let vms: Vec<Value> = records.iter().map(|r| summarize_vm(r, now)).collect();
    let envs = rt.gemini_envs().await;
    let (endpoints, endpoint_tags) = supplier_endpoints(delegated.is_some(), permissions, async {
        (rt.api_endpoints().await, rt.supplier_tags("endpoint"))
    })
    .await;
    let list = aggregate_catalog_with_endpoints(
        &vms,
        &rt.supplier_tags("vm"),
        &envs,
        &rt.supplier_tags("gemini"),
        &endpoints,
        &endpoint_tags,
    );
    let total = list.len();
    json(
        StatusCode::OK,
        &json!({ "ok": true, "data": { "suppliers": list, "total": total } }),
    )
}

/// `PUT|PATCH /api/panel/vms/:id/supplier`.
pub async fn supplier(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let id = seg4(&meta.path);
    if !is_valid_vm_id(&id) {
        return invalid_vm_id();
    }
    let (rt, lc) = match (runtime(&state), lifecycle(&state)) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(r), _) | (_, Err(r)) => return r,
    };
    let now = now_ms(&state) as f64;
    let body = read_json_body(body, 16 * 1024).await.ok();
    let (lc2, id2) = (lc.clone(), id.clone());
    lc.exec
        .run(&id, move || async move {
            let Some(mut vm) = read_vm(&lc2, &id2) else {
                return err(404, "vm_not_found", "vm not found");
            };
            let Some(body) = body.filter(is_plain_object) else {
                return err(400, "invalid_json", "Request body must be a JSON object");
            };
            let afo = rt.afo_config();
            if body.get("owner_user_id").is_some() || body.get("user_id").is_some() {
                let raw = body.get("owner_user_id").or(body.get("user_id"));
                let next = match raw {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) if s.is_empty() => None,
                    other => normalize_owner(other),
                };
                if let Some(o) = &next {
                    if !truthy(afo.get("allow_external_owner_ids")) && !rt.user_exists(o) {
                        return err(404, "user_not_found", "user not found");
                    }
                }
                let prev = vm
                    .get("origin")
                    .filter(|v| truthy(Some(v)))
                    .map(|v| super::js::string(Some(v)))
                    .unwrap_or_else(|| "platform".into());
                let origin = match &next {
                    None => "platform".to_owned(),
                    Some(_) if prev == "user_created" => prev,
                    Some(_) => "admin_assigned".to_owned(),
                };
                let n2 = next.clone();
                let saved = lc2.deps.store.patch(&id2, move |r| {
                    r.set(
                        "owner_user_id",
                        n2.map(JsValue::from).unwrap_or(JsValue::Null),
                    );
                    r.set("origin", origin);
                    Patch::Mutated
                });
                if let Ok(Some(saved)) = saved {
                    vm = obj_value(&saved);
                }
            }
            let fallback = vm
                .get("owner_user_id")
                .filter(|v| truthy(Some(v)))
                .map(|v| super::js::string(Some(v)));
            let source = if truthy(afo.get("enabled")) {
                "afo"
            } else {
                "manual"
            };
            let tag = match rt.supplier_apply(&id2, &body, fallback.as_deref(), source) {
                Ok(t) => t,
                Err(e) => {
                    return ops_err(&OpsError {
                        code: if e.code.is_empty() {
                            "invalid_supplier_tag".into()
                        } else {
                            e.code
                        },
                        ..e
                    });
                }
            };
            let view = attach_supplier(summarize_vm(&vm, now), tag.as_ref());
            ok(json!({
                "id": id2,
                "supplier": view.get("supplier").cloned().unwrap_or(Value::Null),
                "supplier_id": view.get("supplier_id").cloned().unwrap_or(Value::Null),
                "supplier_name": view.get("supplier_name").cloned().unwrap_or(Value::Null),
                "owner_user_id": view.get("owner_user_id").cloned().unwrap_or(Value::Null),
                "vm": view,
            }))
        })
        .await
        .unwrap_or_else(|e| exec_busy(&e))
}

/// `POST /api/panel/vms/:id/restart` (stop + power on on the slot queue, vm2-slot `SlotCmd::Restart`).
pub async fn restart(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let id = seg4(&meta.path);
    if !is_valid_vm_id(&id) {
        return invalid_vm_id();
    }
    let lc = match lifecycle(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Some(svc) = service(&state) else {
        return unavailable();
    };
    let afo_bind = svc
        .ops_runtime
        .as_ref()
        .is_some_and(|rt| truthy(rt.afo_config().get("auto_bind_crag_subscription")));
    let bind = super::lifecycle::may_bind_seat(&state, &auth, &meta) || afo_bind;
    match lc
        .execute(
            &id,
            SlotCmd::Restart {
                bind_subscription: bind,
            },
        )
        .await
    {
        Err(StepError { status: 404, .. }) => err(404, "vm_not_found", "vm not found"),
        Err(e) => err(e.status, &e.code, &e.message),
        Ok(done) => {
            let vm = done.vm.as_ref().map(obj_value).unwrap_or(Value::Null);
            let summary = summarize_vm(&vm, (svc.clock)() as f64);
            let tag = svc.data.supplier_tag(&id).await;
            let boot = done
                .extra
                .get("boot")
                .map(to_serde)
                .unwrap_or_else(|| json!({ "ok": true }));
            ok(json!({
                "vm": attach_supplier(public_vm_boot_view(&summary), tag.as_ref()),
                "restarted": true,
                "boot": boot,
            }))
        }
    }
}

// ---------------------------------------------------------------------------- warmup

/// `normalizeWarmupConfig(raw)` (pool/account-warmup.mjs:45), the fields the routes read.
pub(super) fn warmup_config(raw: Option<&Value>) -> (f64, f64) {
    let clamp = |v: Option<&Value>, min: f64, max: f64, fb: f64| {
        let n = super::js::number(v);
        if !n.is_finite() || n <= 0.0 {
            fb
        } else {
            n.clamp(min, max)
        }
    };
    let src = raw.filter(|v| v.is_object());
    let g = |k: &str| src.and_then(|s| s.get(k));
    (
        clamp(g("target_rpm"), 1.0, 200.0, 30.0),
        clamp(g("fatal_window_hours"), 1.0, 168.0, 6.0),
    )
}

fn iso(ms: i64) -> String {
    vm2_slot::util::iso_from_ms(ms)
}

/// `POST /api/panel/vms/:id/warmup`.
pub async fn warmup(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let (rt, lc) = match (runtime(&state), lifecycle(&state)) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(r), _) | (_, Err(r)) => return r,
    };
    let id = seg4(&meta.path);
    let body = read_json_body_or_empty(body, 1 << 20).await;
    if read_vm(&lc, &id).is_some_and(|v| is_codex(&v)) {
        return msg(400, "warmup 仅支持 Claude 槽位");
    }
    let routing = rt.routing();
    let (default_target, fatal_hours) = warmup_config(routing.get("warmup"));
    let target = match body.get("target_rpm") {
        None | Some(Value::Null) => f64::NAN,
        v => super::js::number(v),
    };
    let now = now_ms(&state);
    let (lc2, id2) = (lc.clone(), id.clone());
    lc.exec
        .run(&id, move || async move {
            let Some(vm) = read_vm(&lc2, &id2) else {
                return msg(404, "vm not found");
            };
            let prev = super::js::path(Some(&vm), &["policy", "warmup"]).cloned();
            let had = prev
                .as_ref()
                .is_some_and(|w| w.is_object() && truthy(w.get("started_at")));
            let since = prev
                .as_ref()
                .and_then(|w| w.get("started_at"))
                .filter(|v| truthy(Some(v)))
                .map(|v| super::js::string(Some(v)));
            let base = rt.success_count_since(&id2, since.as_deref());
            let wanted = if target.is_finite() {
                target
            } else {
                default_target
            };
            let t = if !wanted.is_finite() || wanted <= 0.0 {
                default_target
            } else {
                wanted.clamp(1.0, 200.0)
            };
            let at = iso(now);
            let mut seg = JsObject::new();
            seg.set("started_at", at.clone());
            seg.set("target_rpm", t);
            seg.set("accumulated_minutes", 0.0);
            seg.set("base_success_requests", if had { 0.0 } else { base });
            let mut ev = JsObject::new();
            ev.set("at", at);
            ev.set("kind", if had { "restart" } else { "start" });
            ev.set("target_rpm", t);
            seg.set("events", JsValue::Array(vec![JsValue::Object(ev)]));
            let mut rec = match lc2.deps.store.read(&id2).ok().flatten() {
                Some(r) => r,
                None => return msg(404, "vm not found"),
            };
            let mut policy = rec
                .get("policy")
                .and_then(JsValue::as_object)
                .cloned()
                .unwrap_or_default();
            policy.set("warmup", seg);
            policy.set("maxRpm", t);
            policy.set("rpmOverride", true);
            rec.set("policy", policy.clone());
            if lc2.deps.store.write(&id2, &rec).is_err() {
                return err(500, "vm_write_failed", "vm write failed");
            }
            rt.set_max_rpm_for_vm(&id2, t);
            let summary = super::view::warmup_summary(
                &obj_value(&policy),
                rec.get("schedulable") != Some(&JsValue::Bool(false)),
                fatal_hours,
                now as f64,
            );
            json(StatusCode::OK, &json!({ "ok": true, "warmup": summary }))
        })
        .await
        .unwrap_or_else(|e| exec_busy(&e))
}

/// `POST /api/panel/vms/:id/warmup/graduate`.
pub async fn warmup_graduate(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let (rt, lc) = match (runtime(&state), lifecycle(&state)) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(r), _) | (_, Err(r)) => return r,
    };
    let id = seg4(&meta.path);
    let now = now_ms(&state);
    let (lc2, id2) = (lc.clone(), id.clone());
    lc.exec
        .run(&id, move || async move {
            let Some(mut rec) = lc2.deps.store.read(&id2).ok().flatten() else {
                return msg(404, "vm not found");
            };
            let mut policy = rec.get("policy").and_then(JsValue::as_object).cloned().unwrap_or_default();
            let w = policy.get("warmup").cloned();
            let Some(JsValue::Object(w)) = w.filter(|w| w.get("started_at").is_some_and(JsValue::truthy)) else {
                return msg(409, "该槽位不在预热中");
            };
            let record = json!({
                "graduated_at": iso(now),
                "started_at": to_serde(w.get("started_at").unwrap_or(&JsValue::Null)),
                "accumulated_minutes": w.get("accumulated_minutes").filter(|v| v.truthy()).map(to_serde).unwrap_or(json!(0)),
                "target_rpm": w.get("target_rpm").map(to_serde).unwrap_or(Value::Null),
            });
            policy.remove("warmup");
            policy.remove("maxRpm");
            policy.set("rpmOverride", false);
            rec.set("policy", policy);
            if lc2.deps.store.write(&id2, &rec).is_err() {
                return err(500, "vm_write_failed", "vm write failed");
            }
            // inheritVmScheduling(id, { rpm: true }): the tier RPM, not a pin (applyVmRpm override=false).
            let routing = rt.routing();
            let (_, tier_rpm) = super::patch::resolve_inherit(&routing, &obj_value(&rec));
            let saved = lc2.deps.store.patch(&id2, |r| {
                let mut p = r.get("policy").and_then(JsValue::as_object).cloned().unwrap_or_default();
                let v = if tier_rpm.is_finite() { tier_rpm.clamp(0.0, 1e6) } else { 0.0 };
                p.set("maxRpm", v);
                p.set("rpmOverride", false);
                r.set("policy", p);
                Patch::Mutated
            });
            if let Ok(Some(v)) = saved {
                rt.account_limits(&obj_value(&v), false, true);
            }
            rt.scheduler_config_changed("warmup_graduate");
            json(StatusCode::OK, &json!({ "ok": true, "graduated": record }))
        })
        .await
        .unwrap_or_else(|e| exec_busy(&e))
}

// ---------------------------------------------------------------------------- test schedule

fn typed(e: OpsError, fallback: &str) -> Response {
    let code = if e.code.is_empty() {
        fallback.to_owned()
    } else {
        e.code
    };
    err(e.status, &code, &e.message)
}

/// `GET|PUT|DELETE /api/panel/vms/:id/test-schedule` (`handleVmTestSchedule`).
pub async fn test_schedule(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let id = seg4(&meta.path);
    if !is_valid_vm_id(&id) {
        return invalid_vm_id();
    }
    let rt = match monitor_rt(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Some(svc) = service(&state) else {
        return unavailable();
    };
    if svc.data.record(&id).await.is_none() {
        return err(404, "vm_not_found", "vm not found");
    }
    match meta.method.as_str() {
        "GET" => ok(json!({ "schedule": rt.test_schedule_get(&id) })),
        "DELETE" => {
            rt.test_schedule_remove(&id);
            ok(json!({ "schedule": null }))
        }
        _ => {
            let body = match body_or_400(body, 64 * 1024).await {
                Ok(b) => b,
                Err(r) => return r,
            };
            match rt.test_schedule_save(&id, &body) {
                Ok(s) => ok(json!({ "schedule": s })),
                Err(e) => typed(e, "test_schedule_save_failed"),
            }
        }
    }
}

/// `GET|PUT /api/panel/test-schedule/default`.
pub async fn test_schedule_default(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let rt = match monitor_rt(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if meta.method == "GET" {
        return ok(json!({ "schedule": rt.test_schedule_default() }));
    }
    let body = match body_or_400(body, 16 * 1024).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    match body.get("schedule") {
        None | Some(Value::Null) => {
            rt.test_schedule_clear_default();
            ok(json!({ "schedule": null }))
        }
        Some(s) => match rt.test_schedule_save_default(s) {
            Ok(v) => ok(json!({ "schedule": v })),
            Err(e) => typed(e, "test_schedule_default_failed"),
        },
    }
}

/// `POST /api/panel/test-schedule/sync` (tenants only reach their own slots).
pub async fn test_schedule_sync(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let rt = match monitor_rt(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Some(svc) = service(&state) else {
        return unavailable();
    };
    let mut body = match body_or_400(body, 256 * 1024).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    if auth.identity().role == PanelRole::User {
        let owner = normalize_owner(
            auth.user_id
                .as_ref()
                .map(|s| Value::String(s.clone()))
                .as_ref(),
        );
        let records = svc.data.records().await;
        let owned =
            |vm: &Value| normalize_owner(vm.get("owner_user_id")) == owner && owner.is_some();
        match body.get("scope").and_then(Value::as_str) {
            Some("all") => {
                let ids: Vec<Value> = records
                    .iter()
                    .filter(|v| owned(v))
                    .filter_map(|v| v.get("id").cloned())
                    .collect();
                if let Some(m) = body.as_object_mut() {
                    m.insert("scope".into(), json!("ids"));
                    m.insert("vm_ids".into(), Value::Array(ids));
                }
            }
            Some("ids") => {
                let raw: Vec<Value> = body
                    .get("vm_ids")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let ids: Vec<Value> = raw
                    .iter()
                    .map(|v| trim(&string_or_empty(Some(v))).to_owned())
                    .filter(|id| {
                        records
                            .iter()
                            .any(|r| r.get("id").and_then(Value::as_str) == Some(id) && owned(r))
                    })
                    .map(Value::String)
                    .collect();
                if let Some(m) = body.as_object_mut() {
                    m.insert(
                        "vm_ids".into(),
                        Value::Array(if owner.is_some() { ids } else { Vec::new() }),
                    );
                }
            }
            _ => {}
        }
    }
    match rt.test_schedule_sync(&body) {
        Ok(v) => ok(v),
        Err(e) => typed(e, "test_schedule_sync_failed"),
    }
}

// ---------------------------------------------------------------------------- credential lifecycles

/// `createEmptyLifecycleSummary()` (credential-lifecycles-repo.mjs:510).
pub fn empty_lifecycle_summary() -> Value {
    let bucket = || json!({ "total": 0, "active": 0, "dead": 0, "unloaded": 0, "swapped": 0, "disabled": 0, "deleted": 0, "migrated": 0 });
    json!({
        "total_imported": 0,
        "distinct_accounts": 0,
        "by_status": { "active": 0, "swapped": 0, "unloaded": 0, "revoked": 0, "banned": 0, "disabled": 0, "deleted": 0, "migrated": 0 },
        "dead_total": 0,
        "by_provider": { "anthropic": bucket(), "openai": bucket(), "gemini": bucket() },
        "totals": {
            "requests": 0, "success_requests": 0, "error_requests": 0, "input_tokens": 0, "output_tokens": 0,
            "cache_read_tokens": 0, "cache_creation_tokens": 0, "total_tokens": 0, "total_cost": 0, "actual_cost": 0, "active_ms": 0,
        },
    })
}

fn q_all(search: &str, name: &str) -> Vec<String> {
    let q = search.strip_prefix('?').unwrap_or(search);
    url::form_urlencoded::parse(q.as_bytes())
        .filter(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
        .collect()
}

fn q_trim(search: &str, name: &str) -> Option<String> {
    query_param(search, name)
        .map(|s| trim(&s).to_owned())
        .filter(|s| !s.is_empty())
}

fn q_limit_offset(search: &str) -> (f64, f64) {
    let limit = match query_param(search, "limit") {
        Some(s) if !s.is_empty() => {
            let n = super::js::str_to_number(&s);
            let n = if n.is_nan() || n == 0.0 { 50.0 } else { n };
            n.clamp(1.0, 200.0)
        }
        _ => 50.0,
    };
    let offset = match query_param(search, "offset") {
        Some(s) if !s.is_empty() => {
            let n = super::js::str_to_number(&s);
            if n.is_nan() { 0.0 } else { n.max(0.0) }
        }
        _ => 0.0,
    };
    (limit, offset)
}

fn q_joined(search: &str, name: &str) -> Option<String> {
    let v: Vec<String> = q_all(search, name)
        .into_iter()
        .map(|s| trim(&s).to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    match v.len() {
        0 => None,
        1 => v.into_iter().next(),
        _ => Some(v.join(",")),
    }
}

/// Only operators can select a historical owner. Missing identity or a failed
/// ownership lookup must never fall back to an unrestricted query.
async fn lifecycle_scope(
    auth: &AuthContext,
    search: &str,
    rt: &dyn SlotOpsRuntime,
) -> Option<LifecycleScope> {
    if auth.identity().role != PanelRole::User {
        return Some(LifecycleScope::Operator(q_trim(search, "owner_user_id")));
    }
    let owner = trim(auth.user_id.as_deref()?);
    if owner.is_empty() {
        return None;
    }
    let (vm_ids, gemini_env_ids) = rt.lifecycle_slots(owner).await?;
    Some(LifecycleScope::Tenant {
        owner: owner.to_owned(),
        vm_ids,
        gemini_env_ids,
    })
}

/// `GET /api/panel/credentials/lifecycles`.
pub async fn credential_lifecycles(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let s = meta.search.as_str();
    let include_summary = {
        let raw = query_param(s, "include_summary").unwrap_or_else(|| "1".into());
        let r = trim(&raw).to_lowercase();
        r != "0" && r != "false"
    };
    let empty = || {
        let mut d = json!({ "lifecycles": [], "total": 0 });
        if include_summary {
            d["summary"] = empty_lifecycle_summary();
        }
        ok(d)
    };
    let rt = match runtime(&state) {
        Ok(v) => v,
        Err(_) => return empty(),
    };
    let Some(scope) = lifecycle_scope(&auth, s, rt.as_ref()).await else {
        return empty();
    };
    let (limit, offset) = q_limit_offset(s);
    let mut f = Map::new();
    let put = |f: &mut Map<String, Value>, k: &str, v: Option<String>| {
        if let Some(v) = v {
            f.insert(k.into(), Value::String(v));
        }
    };
    put(
        &mut f,
        "provider",
        q_trim(s, "provider").map(|p| p.to_lowercase()),
    );
    put(&mut f, "slotId", q_trim(s, "slot_id"));
    put(&mut f, "credentialKey", q_trim(s, "credential_key"));
    put(&mut f, "status", q_joined(s, "status"));
    put(&mut f, "endReason", q_trim(s, "end_reason"));
    put(&mut f, "q", q_trim(s, "q"));
    put(&mut f, "since", q_trim(s, "since"));
    put(&mut f, "until", q_trim(s, "until"));
    put(&mut f, "timeField", q_trim(s, "time_field"));
    put(&mut f, "sort", q_trim(s, "sort"));
    f.insert("limit".into(), super::js::num(limit));
    f.insert("offset".into(), super::js::num(offset));
    let filters = Value::Object(f);
    let Some(res) = rt.lifecycles(&filters, &scope, include_summary).await else {
        return empty();
    };
    let items = res
        .get("items")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or(json!([]));
    let total = super::js::num(super::js::number_or0(res.get("total")));
    if include_summary {
        let summary = res
            .get("summary")
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or_else(empty_lifecycle_summary);
        let history = rt.usage_history().map(|h| {
            json!({ "tracked_from": or_null(&[h.get("tracked_from")]), "logs_from": or_null(&[h.get("logs_from")]) })
        });
        return ok(
            json!({ "lifecycles": items, "total": total, "summary": summary, "usage_history": history }),
        );
    }
    ok(json!({ "lifecycles": items, "total": total }))
}

/// `GET /api/panel/credentials/lifecycles/events`.
pub async fn credential_lifecycle_events(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let s = meta.search.as_str();
    let empty = || ok(json!({ "events": [], "total": 0, "by_event_type": {} }));
    let rt = match runtime(&state) {
        Ok(v) => v,
        Err(_) => return empty(),
    };
    let Some(scope) = lifecycle_scope(&auth, s, rt.as_ref()).await else {
        return empty();
    };
    let (limit, offset) = q_limit_offset(s);
    let mut f = Map::new();
    let put = |f: &mut Map<String, Value>, k: &str, v: Option<String>| {
        if let Some(v) = v {
            f.insert(k.into(), Value::String(v));
        }
    };
    put(
        &mut f,
        "provider",
        q_trim(s, "provider").map(|p| p.to_lowercase()),
    );
    put(&mut f, "slotId", q_trim(s, "slot_id"));
    put(&mut f, "lifecycleId", q_trim(s, "lifecycle_id"));
    put(&mut f, "credentialKey", q_trim(s, "credential_key"));
    put(&mut f, "eventType", q_joined(s, "event_type"));
    put(&mut f, "q", q_trim(s, "q"));
    put(&mut f, "since", q_trim(s, "since"));
    put(&mut f, "until", q_trim(s, "until"));
    f.insert("limit".into(), super::js::num(limit));
    f.insert("offset".into(), super::js::num(offset));
    let Some(res) = rt.lifecycle_events(&Value::Object(f), &scope).await else {
        return empty();
    };
    ok(json!({
        "events": res.get("items").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!([])),
        "total": super::js::num(super::js::number_or0(res.get("total"))),
        "by_event_type": res.get("by_event_type").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!({})),
    }))
}

// ---------------------------------------------------------------------------- slot reads / probes

/// `getVm(projectRoot, id)`; no slot service wired → 503 (before any 404).
async fn record_or(state: &PanelState, id: &str) -> Result<Option<Value>, Response> {
    let svc = service(state).ok_or_else(unavailable)?;
    Ok(svc.data.record(id).await)
}

/// `GET /api/panel/vms/:id/health?range=24h|7d`.
pub async fn health(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let id = seg4(&meta.path);
    let Some(_) = (match record_or(&state, &id).await {
        Ok(v) => v,
        Err(r) => return r,
    }) else {
        return msg(404, "vm not found");
    };
    let Ok(rt) = runtime(&state) else {
        return msg(503, "request log unavailable");
    };
    let range = if query_param(&meta.search, "range").as_deref() == Some("7d") {
        "7d"
    } else {
        "24h"
    };
    let (slots, slot_min) = if range == "7d" {
        (84u32, 120u32)
    } else {
        (48, 30)
    };
    let now = now_ms(&state);
    let start = iso(now - i64::from(slots) * i64::from(slot_min) * 60_000);
    let Some((buckets, top)) = rt.health(&id, now, slots, slot_min, &start) else {
        return msg(503, "request log unavailable");
    };
    json(
        StatusCode::OK,
        &json!({ "range": range, "slot_min": slot_min, "start": start, "buckets": buckets, "top_errors": top }),
    )
}

/// `GET /api/panel/vms/:id/diagnose`.
pub async fn diagnose(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let id = seg4(&meta.path);
    let Some(vm) = (match record_or(&state, &id).await {
        Ok(v) => v,
        Err(r) => return r,
    }) else {
        return err(404, "vm_not_found", "vm not found");
    };
    let rt = match runtime(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    ok(rt
        .diagnose(&vm, auth.identity().role == PanelRole::Admin)
        .await)
}

/// `POST /api/panel/vms/:id/exit-probe`.
pub async fn exit_probe(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let id = seg4(&meta.path);
    let Some(vm) = (match record_or(&state, &id).await {
        Ok(v) => v,
        Err(r) => return r,
    }) else {
        return msg(404, "vm not found");
    };
    let rt = match runtime(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let r = rt.exit_probe(&vm).await;
    if r.get("ok") != Some(&Value::Bool(true)) {
        let code = r
            .get("code")
            .filter(|v| truthy(Some(v)))
            .map(|v| super::js::string(Some(v)))
            .unwrap_or_else(|| "exit_probe_failed".into());
        return json(
            StatusCode::BAD_GATEWAY,
            &json!({ "ok": false, "error": { "code": code, "message": r.get("error").cloned() } }),
        );
    }
    let mut data = Map::new();
    data.insert("vm_id".into(), Value::String(id));
    if let Value::Object(m) = r {
        data.extend(m);
    }
    ok(Value::Object(data))
}

/// `POST /api/panel/vms/:id/credentials/sync`.
pub async fn credentials_sync(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let id = seg4(&meta.path);
    let Some(vm) = (match record_or(&state, &id).await {
        Ok(v) => v,
        Err(r) => return r,
    }) else {
        return err(404, "vm_not_found", "VM not found");
    };
    if is_codex(&vm) {
        return err(
            409,
            "credential_kind_mismatch",
            "此同步仅用于 Claude 客户端",
        );
    }
    let rt = match runtime(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match rt.credentials_sync(&vm).await {
        Ok(()) => ok(json!({ "synced": true })),
        Err(a) => reply(a),
    }
}

/// `POST /api/panel/vms/:id/collect-identity`.
pub async fn collect_identity(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let id = seg4(&meta.path);
    let Some(vm) = (match record_or(&state, &id).await {
        Ok(v) => v,
        Err(r) => return r,
    }) else {
        return msg(404, "vm not found");
    };
    let rt = match runtime(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let r = rt.collect_identity(&vm).await;
    if r.get("ok") != Some(&Value::Bool(true)) {
        let message = r
            .get("error")
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(json!("collect failed"));
        let mut e = json!({ "message": message });
        if let Some(c) = r.get("code") {
            e["code"] = c.clone();
        }
        return json(StatusCode::BAD_GATEWAY, &json!({ "ok": false, "error": e }));
    }
    ok(r)
}

/// `POST /api/panel/vms/:id/usage/query`.
pub async fn usage_query(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let id = seg4(&meta.path);
    let body = match read_json_body(body, 4096).await {
        Ok(b) => b,
        Err(e) => {
            let code = e.body["error"]["code"]
                .as_str()
                .unwrap_or("invalid_request")
                .to_owned();
            let message = e.body["error"]["message"]
                .as_str()
                .unwrap_or("invalid JSON body")
                .to_owned();
            return err(e.status.as_u16(), &code, &message);
        }
    };
    let body = if body.is_null() { json!({}) } else { body };
    if !body.is_object() {
        return err(400, "invalid_request", "Request body must be a JSON object");
    }
    let rt = match runtime(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let force = body.get("force_reconcile") == Some(&Value::Bool(true))
        || body.get("reconcile_headers") == Some(&Value::Bool(true));
    let vm = match record_or(&state, &id).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    reply(rt.usage_query(vm.as_ref(), force).await)
}

/// `POST /api/panel/vms/:id/probe`.
pub async fn probe_one(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let rt = match runtime(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    reply(rt.probe_one(&seg4(&meta.path)).await)
}

/// `POST /api/panel/probe`.
pub async fn probe_all(State(state): State<PanelState>, body: Body) -> Response {
    let rt = match runtime(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let body = read_json_body_or_empty(body, 4096).await;
    let pick = |k: &str| match body.get(k) {
        None | Some(Value::Null) => Value::Bool(true),
        Some(v) => v.clone(),
    };
    json(
        StatusCode::OK,
        &rt.probe_all(&pick("hop"), &pick("force")).await,
    )
}

/// `POST /api/panel/vms/:id/claude-reset/query`.
pub async fn claude_reset_query(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let rt = match runtime(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    reply(rt.claude_reset_query(&seg4(&meta.path)).await)
}

/// `POST /api/panel/vms/:id/claude-reset/redeem` (an unreadable body never falls back to the next grant).
pub async fn claude_reset_redeem(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let body = match read_json_body(body, 4096).await {
        Ok(b) => b,
        Err(e) => {
            let message = e.body["error"]["message"]
                .as_str()
                .unwrap_or("invalid JSON body")
                .to_owned();
            return err(400, "invalid_request", &message);
        }
    };
    let rt = match runtime(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let key = meta.headers.get("idempotency-key").map(str::to_owned);
    let card = body.get("card").cloned().unwrap_or(Value::Null);
    reply(
        rt.claude_reset_redeem(&seg4(&meta.path), key.as_deref(), &card)
            .await,
    )
}

/// `GET /api/panel/test-models` (a tenant naming another slot gets 404; refresh is admin-only).
pub async fn test_models(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let s = meta.search.as_str();
    let pick = |a: &str, b: &str| {
        query_param(s, a)
            .filter(|v| !v.is_empty())
            .or_else(|| query_param(s, b))
            .unwrap_or_default()
    };
    let platform = pick("platform", "kind");
    let vm_id = pick("vm_id", "vm");
    let role = auth.identity().role;
    if !vm_id.is_empty() && role == PanelRole::User {
        let owner = normalize_owner(
            auth.user_id
                .as_ref()
                .map(|s| Value::String(s.clone()))
                .as_ref(),
        );
        let vm = match record_or(&state, &vm_id).await {
            Ok(v) => v,
            Err(r) => return r,
        };
        if vm.is_none_or(|v| normalize_owner(v.get("owner_user_id")) != owner) {
            return msg(404, "vm not found");
        }
    }
    let rt = match runtime(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let refresh = role == PanelRole::Admin
        && matches!(
            query_param(s, "refresh").as_deref(),
            Some("1") | Some("true")
        );
    ok(rt.test_models(&vm_id, &platform, refresh).await)
}

fn or_null_opt(v: Option<Value>) -> Value {
    v.filter(|v| truthy(Some(v))).unwrap_or(Value::Null)
}

/// `GET /api/panel/health-probe`.
pub async fn health_probe_get(State(state): State<PanelState>) -> Response {
    let rt = match monitor_rt(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let catalog = rt.platform_catalog().await;
    let config = rt
        .health_monitor_config()
        .filter(|v| truthy(Some(v)))
        .unwrap_or_else(|| {
            rt.routing()
                .get("health_probe")
                .cloned()
                .unwrap_or(Value::Null)
        });
    let snapshot = or_null_opt(rt.health_monitor_snapshot());
    let snapshots = or_null_opt(rt.health_monitor_snapshots());
    ok(
        json!({ "config": config, "snapshot": snapshot, "snapshots": snapshots, "catalog": catalog }),
    )
}

/// `POST /api/panel/health-probe`.
pub async fn health_probe_post(State(state): State<PanelState>, body: Body) -> Response {
    let rt = match monitor_rt(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let body = read_json_body_or_empty(body, 4096).await;
    let platform = match body.get("platform") {
        Some(Value::String(p)) if !trim(p).is_empty() => trim(p).to_lowercase(),
        _ => "all".into(),
    };
    let model = match body.get("model") {
        Some(Value::String(m)) => trim(m).to_owned(),
        _ => String::new(),
    };
    let snapshot = rt
        .health_monitor_run(&platform, (!model.is_empty()).then_some(model.as_str()))
        .await;
    let catalog = rt.platform_catalog().await;
    let config = rt.health_monitor_config().unwrap_or(Value::Null);
    let snapshots = or_null_opt(rt.health_monitor_snapshots());
    ok(
        json!({ "config": config, "snapshot": snapshot, "snapshots": snapshots, "catalog": catalog }),
    )
}

/// `GET /api/panel/usage-probe`.
pub async fn usage_probe_get(State(state): State<PanelState>) -> Response {
    let rt = match runtime(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let config = rt
        .usage_monitor_config()
        .filter(|v| truthy(Some(v)))
        .unwrap_or_else(|| {
            rt.routing()
                .get("usage_probe")
                .cloned()
                .unwrap_or(Value::Null)
        });
    let snapshot = or_null_opt(rt.usage_monitor_snapshot());
    ok(json!({ "config": config, "snapshot": snapshot }))
}

/// `POST /api/panel/usage-probe`.
pub async fn usage_probe_post(State(state): State<PanelState>) -> Response {
    let rt = match runtime(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let snapshot = rt.usage_monitor_run().await;
    let config = rt.usage_monitor_config().unwrap_or(Value::Null);
    ok(json!({ "config": config, "snapshot": snapshot }))
}

/// `GET /api/panel/lifecycle/reconcile` (`?run=1` starts the read-only inventory → 202).
pub async fn lifecycle_reconcile(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let rt = match runtime(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if query_param(&meta.search, "run").as_deref() == Some("1") {
        rt.inventory_start();
        return json(
            StatusCode::ACCEPTED,
            &json!({ "ok": true, "data": { "running": true }, "message": "已开始盘点（只读），稍后 GET 本接口取结果" }),
        );
    }
    let (last, running, last_error) = rt.inventory();
    match last {
        None => json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "code": "inventory_not_run", "message": "还没有盘点结果，加 ?run=1 开始一次（只读）", "running": running, "last_error": last_error } }),
        ),
        Some(r) => json(
            StatusCode::OK,
            &json!({ "ok": true, "data": r, "running": running, "last_error": last_error }),
        ),
    }
}

/// `POST /api/panel/vms/:id/reconcile-fingerprint` (on the slot queue).
pub async fn reconcile_fingerprint(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let (rt, lc) = match (runtime(&state), lifecycle(&state)) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(r), _) | (_, Err(r)) => return r,
    };
    let id = seg4(&meta.path);
    let (lc2, id2) = (lc.clone(), id.clone());
    lc.exec
        .run(&id, move || async move {
            if !lc2.deps.store.exists(&id2) {
                return msg(404, "vm not found");
            }
            let r = rt.reconcile_fingerprint(&id2).await;
            let vm = read_vm(&lc2, &id2).unwrap_or(Value::Null);
            let fp = vm.get("fingerprint");
            let mut data = Map::new();
            data.insert("vm_id".into(), Value::String(id2.clone()));
            if let Value::Object(m) = r {
                data.extend(m);
            }
            data.insert(
                "identity_source".into(),
                or_null(&[super::js::at(fp, "identity_source")]),
            );
            data.insert(
                "has_official_user".into(),
                Value::Bool(truthy(super::js::at(fp, "official_user_id"))),
            );
            data.insert(
                "has_official_machine".into(),
                Value::Bool(truthy(super::js::at(fp, "official_machine_id"))),
            );
            ok(Value::Object(data))
        })
        .await
        .unwrap_or_else(|e| exec_busy(&e))
}

/// `GET /api/panel/vms/create-options`.
pub async fn create_options(State(state): State<PanelState>) -> Response {
    let rt = match runtime(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let routing = rt.routing();
    let vm = vm2_core::routing::normalize::normalize_vm_config(routing.get("vm"));
    let live = rt.create_options().await;
    let mut data = Map::new();
    data.insert("vm".into(), vm);
    for k in ["kvm", "crag_supported", "crag_debian13_kvm_ready"] {
        data.insert(k.into(), live.get(k).cloned().unwrap_or(Value::Null));
    }
    if let Value::Object(m) = rt.afo_view() {
        data.extend(m);
    }
    // The shared hand-filled specs and shared computer database the slot may be built from.
    if let Value::Object(m) = crate::handlers::computer_specs::create_options_sources(&state) {
        data.extend(m);
    }
    ok(Value::Object(data))
}

// ---------------------------------------------------------------------------- pool policy

fn read_int_or_null(v: &Value, min: f64, max: f64, label: &str) -> Result<Option<f64>, String> {
    match v {
        Value::Null => Ok(None),
        Value::String(s) if s.is_empty() => Ok(None),
        Value::Number(n) => {
            let f = n.as_f64().unwrap_or(f64::NAN);
            if f.fract() == 0.0 && f >= min && f <= max {
                Ok(Some(f))
            } else {
                Err(format!(
                    "{label} must be an integer from {min} to {max}, or null"
                ))
            }
        }
        _ => Err(format!(
            "{label} must be an integer from {min} to {max}, or null"
        )),
    }
}

fn patch_pool_weights(
    cur: &mut JsObject,
    level: Option<&Value>,
    weight: Option<f64>,
    weight_unpin: bool,
) -> Patch {
    if weight.is_none() && level.is_none() {
        return Patch::Skip;
    }
    let is_codex = vm2_slot::kind::is_codex_vm(&JsValue::Object(cur.clone()));
    let mut p = cur
        .get("policy")
        .and_then(JsValue::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(w) = weight {
        p.set("weight", w);
        if weight_unpin {
            p.remove("weightPinned");
        } else {
            p.set("weightPinned", true);
        }
    }
    if let Some(l) = level {
        if l.is_null() {
            p.remove("priority");
            p.remove("priorityPinned");
        } else {
            p.set("priority", from_serde(l));
            if is_codex {
                p.set("priorityPinned", true);
            }
        }
    }
    cur.set("policy", p);
    Patch::Mutated
}

/// `POST /api/panel/vms/pool-policy` (batch weight / level / caps; each slot on its own queue).
pub async fn pool_policy(State(state): State<PanelState>, body: Body) -> Response {
    let (rt, lc) = match (runtime(&state), lifecycle(&state)) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(r), _) | (_, Err(r)) => return r,
    };
    let body = read_json_body_or_empty(body, 64 * 1024).await;
    let targets = match super::fleet::slot_policy_targets(&body) {
        Ok(t) => t,
        Err(m) => return msg(400, m),
    };
    let has = |k: &str| body.get(k).is_some();
    let (hw, hl, hc, hr, hs) = (
        has("weight"),
        has("schedule_level"),
        has("max_concurrency"),
        has("max_rpm"),
        has("max_sessions"),
    );
    if !hw && !hl && !hc && !hr && !hs {
        return msg(
            400,
            "weight, schedule_level, max_concurrency, max_rpm or max_sessions required",
        );
    }
    let parse = |k: &str, min: f64, max: f64, code: &str| -> Result<Option<f64>, Response> {
        read_int_or_null(&body[k], min, max, k).map_err(|m| err(400, code, &m))
    };
    let weight = if hw {
        match parse("weight", 1.0, 100.0, "invalid_weight") {
            Ok(v) => Some(v.unwrap_or(10.0)),
            Err(r) => return r,
        }
    } else {
        None
    };
    let level = if hl {
        // Mixed batches validate the value once and apply it only to eligible records.
        match super::patch::parse_schedule_level(&body["schedule_level"], false) {
            Ok(v) => Some(v),
            Err(m) => return msg(400, &m),
        }
    } else {
        None
    };
    let conc = if hc {
        match parse("max_concurrency", 1.0, 256.0, "invalid_concurrency") {
            Ok(v) => v,
            Err(r) => return r,
        }
    } else {
        None
    };
    let rpm = if hr {
        match parse("max_rpm", 0.0, 1_000_000.0, "invalid_rpm") {
            Ok(v) => v,
            Err(r) => return r,
        }
    } else {
        None
    };
    let sessions = if hs {
        match parse("max_sessions", 0.0, 256.0, "invalid_sessions") {
            Ok(v) => v,
            Err(r) => return r,
        }
    } else {
        None
    };
    let weight_unpin = hw
        && (body["weight"].is_null()
            || matches!(&body["weight"], Value::String(s) if s.is_empty()));
    let ids: Vec<String> = match targets {
        Some(ids) => ids,
        None => vm2_slot::vm_file::scan_vm_records(&lc.deps.store.vms_dir())
            .0
            .into_iter()
            .map(|(id, _)| id)
            .collect(),
    };
    let routing = rt.routing();
    let (mut missing, mut items) = (Vec::new(), Vec::new());
    let failed: Vec<Value> = Vec::new();
    for id in ids {
        let (lc2, id2, rt2, routing2, level2) = (
            lc.clone(),
            id.clone(),
            rt.clone(),
            routing.clone(),
            level.clone(),
        );
        let r = lc
            .exec
            .run(&id, move || async move {
                let record = if hw || hl {
                    lc2.deps
                        .store
                        .patch(&id2, |cur| {
                            patch_pool_weights(cur, level2.as_ref(), weight, weight_unpin)
                        })
                        .ok()
                        .flatten()
                } else {
                    lc2.deps.store.read(&id2).ok().flatten()
                };
                let record = record?;
                let set = |k: &str, flag: &str, v: f64| {
                    let _ = lc2.deps.store.patch(&id2, |cur| {
                        let mut p = cur
                            .get("policy")
                            .and_then(JsValue::as_object)
                            .cloned()
                            .unwrap_or_default();
                        p.set(k, v);
                        p.set(flag, true);
                        cur.set("policy", p);
                        Patch::Mutated
                    });
                };
                if let Some(c) = conc {
                    set("maxConcurrency", "concurrencyOverride", c.clamp(0.0, 256.0));
                }
                if let Some(r) = rpm {
                    set("maxRpm", "rpmOverride", r.clamp(0.0, 1e6));
                }
                if let Some(s) = sessions {
                    set("maxSessions", "sessionsOverride", s);
                }
                let (tier_conc, tier_rpm) =
                    super::patch::resolve_inherit(&routing2, &obj_value(&record));
                let inherit_c = hc && conc.is_none();
                let inherit_r = hr && rpm.is_none();
                if inherit_c || inherit_r {
                    let _ = lc2.deps.store.patch(&id2, |cur| {
                        let mut p = cur
                            .get("policy")
                            .and_then(JsValue::as_object)
                            .cloned()
                            .unwrap_or_default();
                        if inherit_c {
                            p.set(
                                "maxConcurrency",
                                if tier_conc.is_finite() {
                                    tier_conc.clamp(0.0, 256.0)
                                } else {
                                    2.0
                                },
                            );
                            p.set("concurrencyOverride", false);
                        }
                        if inherit_r {
                            p.set(
                                "maxRpm",
                                if tier_rpm.is_finite() {
                                    tier_rpm.clamp(0.0, 1e6)
                                } else {
                                    0.0
                                },
                            );
                            p.set("rpmOverride", false);
                        }
                        cur.set("policy", p);
                        Patch::Mutated
                    });
                }
                let fresh = read_vm(&lc2, &id2).unwrap_or_else(|| obj_value(&record));
                // applyVmConcurrency / applyVmRpm account sync, pins first, then inherited values.
                if conc.is_some() || rpm.is_some() {
                    rt2.account_limits(&fresh, conc.is_some(), rpm.is_some());
                }
                if inherit_c || inherit_r {
                    rt2.account_limits(&fresh, inherit_c, inherit_r);
                }
                let policy = fresh.get("policy").cloned().unwrap_or(json!({}));
                let codex = is_codex(&fresh);
                let (level, level_mode, manual_level) = if codex {
                    let manual = super::quota::codex_manual_schedule_level_of(Some(&fresh));
                    if rt2.codex_degraded(&id2) {
                        (Some(1.0), "fixed", manual)
                    } else if let Some(m) = manual {
                        (Some(m), "manual", Some(m))
                    } else {
                        (None, "auto", None)
                    }
                } else {
                    let manual = super::quota::manual_schedule_level_of(Some(&fresh));
                    (manual, if manual.is_some() { "manual" } else { "auto" }, manual)
                };
                let item = json!({
                    "id": id2,
                    "weight": super::summary::effective_slot_weight(Some(&policy)),
                    "schedule_level": level.map(super::js::num).unwrap_or(json!("auto")),
                    "schedule_level_mode": level_mode,
                    "schedule_level_manual": manual_level.map(super::js::num).unwrap_or(Value::Null),
                    "max_concurrency": super::js::coalesce_null(&[policy.get("maxConcurrency")]),
                    "concurrency_override": truthy(policy.get("concurrencyOverride")),
                    "max_rpm": super::js::coalesce_null(&[policy.get("maxRpm")]),
                    "max_sessions": super::js::coalesce_null(&[policy.get("maxSessions")]),
                });
                Some(item)
            })
            .await;
        match r {
            Ok(Some(item)) => items.push(item),
            Ok(None) => missing.push(Value::String(id)),
            Err(e) => {
                let _ = e;
                missing.push(Value::String(id));
            }
        }
    }
    let n = items.len();
    if n > 0 && (hw || hl || sessions.is_some()) {
        rt.scheduler_config_changed("pool_policy");
    }
    ok(json!({ "updated": n, "missing": missing, "failed": failed, "items": items }))
}

// ---------------------------------------------------------------------------- test chat / count tokens / desktop

/// `POST /api/panel/vms/:id/test-chat` (always 200 with the run result, like Node).
pub async fn test_chat(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let rt = match runtime(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let b = read_json_body_or_empty(body, 64 * 1024).await;
    let pick = |a: &str, b2: &str| {
        b.get(a)
            .filter(|v| truthy(Some(v)))
            .or_else(|| b.get(b2).filter(|v| truthy(Some(v))))
            .cloned()
    };
    let args = json!({
        "model": pick("model", "model_id").unwrap_or(json!("")),
        "prompt": pick("prompt", "message").unwrap_or(json!("")),
        "max_tokens": b.get("max_tokens").cloned().unwrap_or(Value::Null),
        "reasoning_effort": pick("reasoning_effort", "effort").unwrap_or(Value::Null),
        "timeout_ms": pick("timeout_ms", "timeoutMs").unwrap_or(Value::Null),
        "fingerprint": b.get("fingerprint").cloned().unwrap_or(Value::Null),
    });
    ok(rt.test_chat(&seg4(&meta.path), &args).await)
}

/// Matches `gateway_proto::is_count_tokens_enabled`: open by default, disabled only when
/// `routing.compatibility.count_tokens === false`.
pub(crate) fn is_count_tokens_enabled(routing: &Value) -> bool {
    super::js::path(Some(routing), &["compatibility", "count_tokens"]) != Some(&Value::Bool(false))
}

/// `POST /api/panel/vms/:id/count-tokens` (open by default; 404 only when `compatibility.count_tokens === false`).
pub async fn count_tokens(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let rt = match runtime(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if !is_count_tokens_enabled(&rt.routing()) {
        return err(404, "not_found", "not found");
    }
    let id = seg4(&meta.path);
    let Some(vm) = (match record_or(&state, &id).await {
        Ok(v) => v,
        Err(r) => return r,
    }) else {
        return err(404, "vm_not_found", "vm not found");
    };
    let raw_mode = super::js::coalesce(&[
        vm.get("credential_mode").filter(|v| truthy(Some(v))),
        super::js::path(Some(&vm), &["claude", "mode"]).filter(|v| truthy(Some(v))),
        vm.get("claude_mode"),
    ])
    .map(|v| string_or_empty(Some(v)))
    .unwrap_or_default();
    let mode = vm2_slot::credentials::normalize_credential_mode(&raw_mode);
    if mode != "setup-token" && mode != "official-setup-token" && mode != "apikey" {
        return err(
            400,
            "count_tokens_unsupported",
            "count_tokens 只支持 Setup Token / Console API Key，完整 OAuth 走 Claude Code Messages usage",
        );
    }
    let b = read_json_body_or_empty(body, 256 * 1024).await;
    let model = trim(&string_or_empty(
        b.get("model")
            .filter(|v| truthy(Some(v)))
            .or(b.get("model_id")),
    ))
    .to_owned();
    let messages = b.get("messages").and_then(Value::as_array).cloned();
    if model.is_empty() || messages.as_ref().is_none_or(|m| m.is_empty()) {
        return err(400, "invalid_request", "model 与 messages 必填");
    }
    let mut ab = json!({ "model": model, "messages": messages });
    if let Some(sys) = b.get("system").filter(|v| !v.is_null()) {
        ab["system"] = sys.clone();
    }
    if let Some(t) = b.get("tools").filter(|v| v.is_array()) {
        ab["tools"] = t.clone();
    }
    let raw_t = super::js::number(
        b.get("timeout_ms")
            .filter(|v| truthy(Some(v)))
            .or(b.get("timeoutMs")),
    );
    let t = if raw_t.is_finite() && raw_t != 0.0 {
        raw_t
    } else {
        45000.0
    };
    let hop = rt.count_tokens(&id, &ab, t.clamp(5000.0, 120000.0)).await;
    if hop.get("ok") != Some(&Value::Bool(true)) {
        let e = super::js::path(Some(&hop), &["body", "error"])
            .cloned()
            .unwrap_or(json!({}));
        let mut error = json!({
            "code": e.get("code").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!("count_tokens_failed")),
            "message": e.get("message").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!("count_tokens 失败")),
        });
        if let Some(ty) = e.get("type").filter(|v| truthy(Some(v))) {
            error["type"] = ty.clone();
        }
        let status = hop
            .get("status")
            .and_then(Value::as_u64)
            .filter(|s| *s != 0)
            .unwrap_or(502);
        return json(st(status as u16), &json!({ "ok": false, "error": error }));
    }
    let usage = hop
        .get("body")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or(Value::Null);
    ok(json!({
        "vm_id": id,
        "model": model,
        "credential_mode": mode,
        "input_tokens": super::js::num(super::js::number_or0(super::js::path(Some(&hop), &["body", "input_tokens"]))),
        "usage": usage,
        "via": hop.get("via").cloned(),
    }))
}

/// `GET /api/panel/vms/:id/desktop`.
pub async fn desktop_get(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let id = seg4(&meta.path);
    let Some(vm) = (match record_or(&state, &id).await {
        Ok(v) => v,
        Err(r) => return r,
    }) else {
        return err(404, "vm_not_found", "vm not found");
    };
    let rt = match runtime(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match rt.desktop_status(&vm).await {
        Ok(v) => ok(v),
        Err(m) => err(502, "desktop_status_failed", &m),
    }
}

/// `POST /api/panel/vms/:id/desktop {enabled}`.
pub async fn desktop_post(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let b = read_json_body_or_empty(body, 1024).await;
    let Some(Value::Bool(enabled)) = b.get("enabled").cloned() else {
        return err(400, "bad_request", "enabled (boolean) required");
    };
    let rt = match runtime(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let r = rt.desktop_set(&seg4(&meta.path), enabled).await;
    if r.get("ok") != Some(&Value::Bool(true)) {
        let status = r
            .get("status")
            .and_then(Value::as_u64)
            .filter(|s| *s != 0)
            .unwrap_or(409);
        let m: String = string_or_empty(r.get("message"))
            .chars()
            .take(240)
            .collect();
        return json(
            st(status as u16),
            &json!({ "ok": false, "error": { "code": r.get("code").cloned(), "message": m } }),
        );
    }
    ok(json!({ "enabled": r.get("enabled").cloned(), "state": r.get("state").cloned() }))
}

#[cfg(test)]
mod tests {
    use super::is_count_tokens_enabled;
    use serde_json::json;

    #[test]
    fn batch_priority_sets_pinned_codex_level_and_preserves_other_policy_fields() {
        use super::{Patch, obj_value, patch_pool_weights};
        use vm2_slot::json_bridge::object_from_serde;
        for platform in ["openai", "anthropic"] {
            let mut vm = object_from_serde(
                &json!({"platform":platform, "policy":{"priority":8,"weight":12}}),
            )
            .unwrap();
            let result = patch_pool_weights(&mut vm, Some(&json!(10)), None, false);
            assert!(matches!(result, Patch::Mutated));
            let after_set = obj_value(&vm);
            assert_eq!(after_set["policy"]["priority"], 10);
            assert_eq!(
                after_set["policy"]["priorityPinned"],
                if platform == "openai" {
                    json!(true)
                } else {
                    json!(null)
                }
            );
            assert_eq!(after_set["policy"]["weight"], 12);
            patch_pool_weights(&mut vm, Some(&serde_json::Value::Null), Some(23.), false);
            let value = obj_value(&vm);
            assert_eq!(value["policy"]["weight"], 23);
            assert_eq!(value["policy"]["weightPinned"], true);
            assert_eq!(value["policy"]["priority"], json!(null));
            assert_eq!(value["policy"]["priorityPinned"], json!(null));
        }
    }

    #[tokio::test]
    async fn delegated_supplier_catalog_excludes_endpoint_only_and_overlapping_sources() {
        let vms = [json!({"id":"vm","supplier":{"supplier_id":"shared"}})];
        for allowed in [false, true] {
            let permissions = crate::app::IntegrationPermissions {
                read_endpoints: allowed,
                ..Default::default()
            };
            let (endpoints, tags) = super::supplier_endpoints(true, Some(axum::Extension(permissions)), async {
                assert!(allowed, "unauthorized endpoint source was polled");
                (vec![json!({"id":"e"}),json!({"id":"other"})],vec![
                    ("e".into(),json!({"supplier_id":"shared","supplier_email":"exclusive@example.org"})),
                    ("other".into(),json!({"supplier_id":"exclusive"})),
                ])
            }).await;
            let rows =
                super::aggregate_catalog_with_endpoints(&vms, &[], &[], &[], &endpoints, &tags);
            assert_eq!(rows.len(), 1 + usize::from(allowed));
            assert_eq!(rows[0]["supplier_email"].is_string(), allowed);
        }
    }

    #[test]
    fn panel_count_tokens_switch_defaults_open_and_only_explicit_false_disables() {
        assert!(is_count_tokens_enabled(&json!({})));
        assert!(is_count_tokens_enabled(&json!({ "compatibility": {} })));
        assert!(is_count_tokens_enabled(
            &json!({ "compatibility": { "count_tokens": true } })
        ));
        assert!(!is_count_tokens_enabled(
            &json!({ "compatibility": { "count_tokens": false } })
        ));
    }

    /// Start and restart give a CRAG slot without a license a seat for the same callers: the
    /// master key and a same-origin administrator session.
    #[tokio::test]
    async fn restart_binds_a_seat_for_the_same_callers_as_start() {
        use crate::auth::{AuthContext, AuthKind};
        use crate::handlers::slots::credw::refresh::admin_refresh_tests::{
            NoopRt, test_lifecycle_on,
        };
        use crate::handlers::slots::{ListInputs, SlotDataSource, SlotsService};
        use axum::{Extension, extract::State};
        use std::sync::Arc;

        struct Empty;
        #[async_trait::async_trait]
        impl SlotDataSource for Empty {
            async fn records(&self) -> Vec<serde_json::Value> {
                Vec::new()
            }
            async fn inputs(&self, _: &[serde_json::Value], _: bool) -> ListInputs {
                ListInputs::default()
            }
        }

        let root = std::env::temp_dir().join(vm2_slot::lifecycle::power::uuid_v4());
        std::fs::create_dir_all(root.join("vms")).unwrap();
        let record = root.join("vms").join("vm-a.json");
        std::fs::write(
            &record,
            r#"{"id":"vm-a","status":"running","dataplane":"crag"}"#,
        )
        .unwrap();
        let runtime = Arc::new(NoopRt::default());
        let slots = SlotsService::new(Arc::new(Empty), Arc::new(|| 1_770_000_000_000))
            .with_lifecycle(test_lifecycle_on(&root, runtime.clone()));
        let state = crate::state::PanelStateBuilder::new(
            crate::config::PanelConfig::from_env(crate::config::Env::from_pairs([(
                "VM2API_ADMIN_USER",
                "admin",
            )])),
            Arc::new(crate::store::MemorySettings::new()),
            Arc::new(crate::store::MemoryUsers::new()),
            Arc::new(crate::store::MemorySessions::new()),
        )
        .slots(Arc::new(slots))
        .build();

        let session = |role: &str| AuthContext {
            kind: AuthKind::Session,
            user: Some("someone".into()),
            role: Some(role.into()),
            ..AuthContext::master()
        };
        for (auth, site, binds) in [
            (session("admin"), "same-origin", true),
            (session("admin"), "cross-site", false),
            (session("user"), "same-origin", false),
            (AuthContext::master(), "cross-site", true),
        ] {
            for action in ["start", "restart"] {
                let path = format!("/api/panel/vms/vm-a/{action}");
                let mut headers = axum::http::HeaderMap::new();
                headers.insert("sec-fetch-site", site.parse().unwrap());
                let meta = Extension(crate::handlers::RequestMeta {
                    method: "POST".into(),
                    raw_url: path.clone(),
                    path,
                    search: String::new(),
                    headers: crate::node_headers::NodeHeaders::from_header_map(&headers),
                    remote_addr: None,
                    encrypted: true,
                });
                let (state, auth) = (State(state.clone()), Extension(auth.clone()));
                if action == "start" {
                    super::super::lifecycle::start(state, meta, auth).await;
                } else {
                    super::restart(state, meta, auth).await;
                }
                let got = std::mem::take(&mut *runtime.binds.lock().unwrap());
                assert_eq!(got, [binds], "{action} {site}");
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
