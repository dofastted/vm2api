//! Hot routing reload, tier concurrency/RPM/session-slot synchronization, kernel persona/idle
//! reload, synchronous review-gate rebuild, and backup restore hot-reload.
//!
//! Ported from `vm2d/src/wire/hot.rs` onto `kin-gateway`'s shared runtime with zero
//! `vm2-dataplane` dependency:
//! - [`ProcessRoutingHooks`]: replaces the simplified `GatewayRoutingHooks` with full hot-apply
//!   (`sync_claude_kernel_configs`, `reload_claude_kernels_when_idle` using
//!   `vm2_sched_helpers::dataplane::envelope::gateway_policy_ready`, `ProcessTierWorld`,
//!   `LateMonitors`, `Usage`, `CodexCooldownRevalidator`, `Retention`, Gemini `apply-policy`,
//!   and immediate `GatewayStore::runtime_view.refresh_files_now()`);
//! - [`GateRebuild`]: wraps `MutationObserver` so writes to review-gate / risk / refusal /
//!   settings paths synchronously refresh `GatewayStore::risk` and rebuild `Vm2RiskEngine`'s
//!   `GateConfig` before the HTTP response returns;
//! - [`RestoreHot`]: reloads `routing.json`, logging mode/muted/retention, runtime view, and
//!   `Vm2RiskEngine` gate config after backup restore.

use crate::codex_cooldown_revalidation::CodexCooldownRevalidator;
use crate::cp_wire::host::HostPlane;
use crate::cp_wire::monitors::LateMonitors;
use crate::cp_wire::p6r::P6Runtime;
use crate::cp_wire::retention::{Retention, RetentionConfig};
use crate::cp_wire::slots::{ResyncCallback, SlotPlane};
use crate::cp_wire::usage::Usage;
use async_trait::async_trait;
use gateway_risk::Vm2RiskEngine;
use gateway_store::{FleetSnapshotStore, GatewayStore};
use scheduler_core::SchedulerEngine;
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use vm2_gemini_admin::host_api::HostApi;
use vm2_panel::routing::{RoutingHooks, RoutingRuntime, TelemetryChange};
use vm2_sched_helpers::dataplane::envelope::gateway_policy_ready;
use vm2_sched_helpers::dataplane::uds::KernelClient;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};

/// Run an async call from a synchronous hook on the multi-thread Tokio runtime.
pub fn block<T: Send>(f: impl std::future::Future<Output = T> + Send) -> Option<T> {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            Some(tokio::task::block_in_place(|| h.block_on(f)))
        }
        _ => None,
    }
}

/// Late-bound dependencies attached once the control plane finishes assembly.
pub struct HotDeps {
    pub failover: std::sync::Weak<gateway_upstream::FailoverRunner>,
    pub slots: Arc<SlotPlane>,
    pub host: Arc<HostPlane>,
    pub p6r: Arc<P6Runtime>,
    pub retention: Arc<Retention>,
    pub gemini_host: Arc<dyn HostApi>,
    pub routing: Arc<RoutingRuntime>,
}

/// Full control-plane [`RoutingHooks`] implementation.
pub struct ProcessRoutingHooks {
    pub engine: Arc<SchedulerEngine>,
    pub gateway_store: Arc<GatewayStore>,
    pub on_resync: ResyncCallback,
    pub cooldown_revalidator: Arc<CodexCooldownRevalidator>,
    pub routing_file: PathBuf,
    pub deps: OnceLock<HotDeps>,
    pub monitors: OnceLock<Arc<LateMonitors>>,
    pub usage_plane: OnceLock<Arc<Usage>>,
    last_reset_priority: parking_lot::Mutex<Option<[bool; 3]>>,
}

/// `reset_priority` of each vendor; only an explicit `false` turns it off.
fn reset_priority_flags(routing: &Value) -> [bool; 3] {
    use vm2_core::routing::vendors;
    vendors::NAMES.map(|name| {
        vendors::scheduler(routing, name).and_then(|s| s.get("reset_priority"))
            != Some(&Value::Bool(false))
    })
}

impl ProcessRoutingHooks {
    pub fn new(
        engine: Arc<SchedulerEngine>,
        gateway_store: Arc<GatewayStore>,
        on_resync: ResyncCallback,
        cooldown_revalidator: Arc<CodexCooldownRevalidator>,
        routing_file: PathBuf,
    ) -> Self {
        Self {
            engine,
            gateway_store,
            on_resync,
            cooldown_revalidator,
            routing_file,
            deps: OnceLock::new(),
            monitors: OnceLock::new(),
            usage_plane: OnceLock::new(),
            last_reset_priority: parking_lot::Mutex::new(None),
        }
    }

    /// Publish updated `routing.json` to kernel installer and immediately refresh `GatewayStore`'s
    /// `runtime_view` file snapshot so the Rust dataplane sees the new config without lag.
    pub fn publish(&self, doc: &Value) {
        if let Some(d) = self.deps.get() {
            if let Some(runner) = d.failover.upgrade() {
                runner.configure_tool_history(doc);
            }
            *d.host.kernel_routing.cur.write() =
                vm2_core::routing::vendors::project(doc, "anthropic");
        }
        self.gateway_store.runtime_view.refresh_files_now();
    }
}

#[async_trait]
impl RoutingHooks for ProcessRoutingHooks {
    async fn ws_account_sync(&self, routing: &Value) -> Value {
        let Some(d) = self.deps.get() else {
            return json!("failed");
        };
        match d
            .host
            .codex_supervisor
            .reload_shared_request_limit(routing)
            .await
        {
            "updated" | "no_accounts" => json!("applied"),
            status => json!(status),
        }
    }

    async fn ws_warm_reload(&self, routing: &Value) -> Value {
        let Some(d) = self.deps.get() else {
            return json!({"status":"failed"});
        };
        d.host
            .codex_supervisor
            .reload_shared_warm_settings(routing)
            .await
    }

    fn routing_version(&self) -> Option<u64> {
        Some(self.gateway_store.runtime_view.routing().version)
    }

    async fn loaded_routing(&self, wait: bool) -> Option<Arc<gateway_store::RoutingSnapshot>> {
        let runtime = &self.gateway_store.runtime_view;
        let version = runtime.routing().version;
        if wait {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            while runtime
                .scheduler_routing()
                .is_none_or(|s| s.version < version)
                && tokio::time::Instant::now() < deadline
            {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        }
        runtime.scheduler_routing()
    }
    async fn capacity_slots(&self, routing: &Value, vendor: &str, apply: bool) -> Value {
        use vm2_core::routing::capacity::{Capacity, table};
        use vm2_slot::vm_file::{Patch, scan_vm_records};
        let Some(d) = self.deps.get() else {
            return json!({"updated":0,"skipped":0,"failed":1});
        };
        let (records, unreadable) = if vendor == "google" {
            Default::default()
        } else {
            scan_vm_records(&d.slots.vm_store.vms_dir())
        };
        let kernel = vm2_hostports::execution::HostInstallOps {
            deps: d.host.exec_deps.clone(),
            bind: false,
        };
        let (mut updated, mut skipped, mut failed) = (0usize, 0usize, unreadable.len());
        for (id, raw) in records {
            let is_target = |vm: &JsValue| vm2_slot::kind::is_codex_vm(vm) == (vendor == "openai");
            if !is_target(&JsValue::Object(raw.clone())) {
                continue;
            }
            // Check the latest policy inside the record lock, including changes since preview.
            let mut custom = false;
            let mut refresh = |record: &mut JsObject| {
                let vm = JsValue::Object(record.clone());
                if !is_target(&vm) {
                    return Patch::Skip;
                }
                let codex = vm2_slot::kind::is_codex_vm(&vm);
                let raw = to_serde(&vm);
                let account = vm2_schedcfg::claude::resolve_account_session_key(&raw);
                let acc = if codex {
                    None
                } else {
                    vm2_sched_helpers::claude::lookup(&account, &id, |k| {
                        d.p6r.accounts.get(k).map(Value::Object)
                    })
                };
                let limits = Capacity::resolve(routing, &raw, acc.as_ref(), codex);
                custom = limits.concurrency.is_some()
                    || (!codex && (limits.sessions.is_some() || limits.subagents.is_some()));
                if custom || !apply {
                    return Patch::Skip;
                }
                let mut policy = record
                    .get("policy")
                    .and_then(JsValue::as_object)
                    .cloned()
                    .unwrap_or_default();
                policy.set("maxConcurrency", from_serde(limits.max_concurrency()));
                policy.set("concurrencyOverride", false);
                if !codex {
                    policy.set(
                        "sessionSlots",
                        from_serde(&limits.defaults["session_slots"]),
                    );
                    policy.set("sessionSlotsOverride", false);
                    policy.set(
                        "maxSubagentsPerSession",
                        from_serde(&limits.defaults["max_subagents_per_session"]),
                    );
                    policy.set("maxSubagentsPerSessionOverride", false);
                }
                record.set("policy", policy);
                Patch::Mutated
            };
            if apply {
                let Ok(Some(record)) = d.slots.lifecycle.patch_record(&id, refresh).await else {
                    failed += 1;
                    continue;
                };
                let vm = JsValue::Object(record);
                if !is_target(&vm) {
                    continue;
                }
                if !custom
                    && !vm2_slot::kind::is_codex_vm(&vm)
                    && vm2_kernelops::install::InstallOps::write_kernel_config(
                        &kernel,
                        &to_serde(&vm),
                    )
                    .is_err()
                {
                    failed += 1;
                    continue;
                }
            } else {
                let mut preview = raw;
                refresh(&mut preview);
            }
            if custom {
                skipped += 1;
            } else {
                updated += 1;
            }
        }
        if vendor == "openai" {
            let supervisor = &d.host.codex_supervisor;
            let accounts = supervisor.reload_shared_request_limit(routing).await;
            let warm = supervisor.reload_shared_warm_settings(routing).await;
            let status = if accounts == "failed" {
                json!("failed")
            } else {
                warm["status"].clone()
            };
            return json!({"updated":updated,"skipped":skipped,"failed":failed,"ws_warm_status":status});
        }
        if vendor != "google" {
            return json!({"updated":updated,"skipped":skipped,"failed":failed});
        }
        let payload =
            json!({"policy":{"capacity_defaults":table(routing)}, "apply_capacity": apply});
        let host = d.gemini_host.call("apply-policy", payload).await;
        let gemini_synced = match host {
            Ok(res) if res["capacity_updated"].is_number() => {
                updated += res["capacity_updated"].as_u64().unwrap_or_default() as usize;
                skipped += res["capacity_skipped"].as_u64().unwrap_or_default() as usize;
                failed += res["capacity_failed"].as_u64().unwrap_or_default() as usize;
                true
            }
            _ => false,
        };
        json!({"updated":updated,"skipped":skipped,"failed":failed,"gemini_synced":gemini_synced})
    }

    fn health_probe(&self, cfg: &Value) {
        if let Some(m) = self.monitors.get() {
            RoutingHooks::health_probe(m.as_ref(), cfg);
        }
    }

    fn usage_probe(&self, cfg: &Value) {
        if let Some(u) = self.usage_plane.get() {
            apply_usage_probe_config(&u.monitor(), cfg);
        }
    }

    fn quota_cooldown_revalidation(&self, cfg: &Value) {
        self.cooldown_revalidator.set_config(cfg);
    }

    fn warmup(&self, cfg: &Value) {
        if let Some(m) = self.monitors.get() {
            RoutingHooks::warmup(m.as_ref(), cfg);
        }
    }

    fn scheduler_reload(&self, routing: &Value, _pool_scheduler_config: &Value) {
        let next_rp = reset_priority_flags(routing);
        let rp_changed = {
            let mut prev = self.last_reset_priority.lock();
            let changed = prev.is_some_and(|old| old != next_rp);
            *prev = Some(next_rp);
            changed
        };
        self.publish(routing);
        if &self.gateway_store.runtime_view.routing().raw != routing {
            self.gateway_store.runtime_view.reload_routing_now();
        }
        (self.on_resync)("panel_routing_save");
        if rp_changed {
            let armed = self
                .engine
                .arm_cold_node_canaries(self.engine.now_ms(), 0, 0);
            tracing::info!(
                reset_priority = ?next_rp,
                canary_armed = armed,
                "reset_priority changed; armed cold-node canary wakeups"
            );
        }
    }

    fn kernel_persona(&self, routing: &Value) -> Value {
        match self.deps.get() {
            Some(d) => sync_claude_kernel_configs(&d.slots, &d.host, routing),
            None => json!({ "updated": 0, "skipped": 0 }),
        }
    }

    async fn kernel_reload(&self, routing: &Value, idle_only: bool) -> f64 {
        let Some(d) = self.deps.get() else {
            return 0.0;
        };
        // RoutingRuntime passes idle_only=true for a stream timeout change alone.
        // Preserve the Claude reload count and don't wait for Claude jobs to drain
        // before publishing a changed byte limit to the shared Codex daemon.
        if !idle_only {
            d.host
                .codex_supervisor
                .reload_shared_request_limit(routing)
                .await;
        }
        reload_claude_kernels_when_idle(&d.slots, &d.host, routing, idle_only).await
    }

    async fn sticky_stats(&self, routing: &Value) -> Value {
        crate::cp_wire::p10live::sticky_stats(&self.engine, routing)
    }

    async fn telemetry_sync(&self, routing: &Value, change: &TelemetryChange) -> Value {
        let Some(d) = self.deps.get() else {
            return json!({ "updated": 0, "queued": 0, "skipped": 0, "failed": [] });
        };
        vm2_hostports::telemetry::sync_telemetry_upload_interval(&d.host.exec_deps, routing, change)
            .await
    }

    fn request_log(&self, cfg: &Value) {
        if let Some(d) = self.deps.get() {
            d.retention.set_config(cfg);
        }
        // Equal-length edits (e.g. 100000 → 200000) may share an mtime.
        self.gateway_store.runtime_view.reload_routing_now();
    }

    fn failover(&self, _cfg: &Value) {
        self.gateway_store.runtime_view.refresh_files_now();
    }

    async fn gemini_apply(&self, policy: &Value) -> Result<(f64, f64), String> {
        let Some(d) = self.deps.get() else {
            return Err("gemini_host_unavailable".into());
        };
        match d
            .gemini_host
            .call("apply-policy", json!({ "policy": policy }))
            .await
        {
            Ok(res) => {
                let n = |k: &str| res.get(k).and_then(Value::as_f64).unwrap_or(0.0);
                Ok((n("shards_updated"), n("shards_total")))
            }
            Err(e) => Err(if e.inner.code.is_empty() {
                "gemini_host_unavailable".into()
            } else {
                e.inner.code.clone()
            }),
        }
    }

    fn gemini_default_prompt_mode_changed(&self, mode: &str, gemini_policy: &Value) {
        let Some(d) = self.deps.get() else {
            return;
        };
        let host = Arc::clone(&d.gemini_host);
        let mode_owned = mode.to_owned();
        let policy = gemini_policy.clone();
        tokio::spawn(async move {
            if let Err(err) = host.call("apply-policy", json!({ "policy": policy })).await {
                tracing::warn!(
                    mode = %mode_owned,
                    code = %err.inner.code,
                    "background gemini apply-policy broadcast failed"
                );
            }
        });
    }

    fn tier_rpm(&self, tiers_v: &Value) -> Value {
        let Some(d) = self.deps.get() else {
            return json!({ "default": 0, "pro": 0, "max": 0, "skipped": 0 });
        };
        let routing = (*d.routing.current()).clone();
        let out = tiers::apply_routing_tier_rpm(&ProcessTierWorld(d.p6r.clone(), routing), tiers_v);
        flush_accounts_then_resync(&d.p6r, &self.on_resync);
        out
    }

    fn scheduler_telemetry(&self) {
        (self.on_resync)("routing_telemetry");
    }
}

fn flush_accounts_then_resync(p6r: &P6Runtime, on_resync: &ResyncCallback) {
    let flusher = p6r.accounts.flusher.clone();
    if let Some(Err(e)) = block(async move { flusher.flush().await }) {
        tracing::warn!(error = %e, "[routing] account flush before resync failed");
    }
    on_resync("routing_tiers");
}

// ----------------------------------------------------------------------------- kernels

fn kernel_ctx_models(host: &HostPlane) -> Option<JsObject> {
    host.model_policy_models
        .read()
        .clone()
        .map(|m| from_serde(&m))
        .and_then(|m| match m {
            JsValue::Object(o) => Some(o),
            _ => None,
        })
}

/// `slotHost(vm)`: a cluster slot runs the CLIs baked at `/opt/kin-live`, not the slot home's.
fn slot_host_shape(vm: &JsValue) -> vm2_slot::kernel_config::HostShape {
    if vm2_hostports::host::node_id(&to_serde(vm)).is_some() {
        vm2_cluster::node_boot::node_host_shape()
    } else {
        vm2_slot::kernel_config::HostShape::default()
    }
}

/// `syncClaudeKernelConfigs(projectRoot, routing)`: rewrites `kernel.json` for every Claude slot.
pub fn sync_claude_kernel_configs(slots: &SlotPlane, host: &HostPlane, routing: &Value) -> Value {
    let root = slots.project_root.to_string_lossy().into_owned();
    let models = kernel_ctx_models(host);
    let env = &host.env;
    let routing_js = from_serde(routing);
    let (mut updated, mut skipped) = (0u32, 0u32);
    for (_, rec) in vm2_slot::vm_file::scan_vm_records(&slots.vm_store.vms_dir()).0 {
        let listed = JsValue::Object(rec.clone());
        if vm2_slot::kind::is_codex_vm(&listed) {
            continue;
        }
        let id = rec.get("id").map(JsValue::to_js_string).unwrap_or_default();
        let Some(vm) = slots.vm_store.read(&id).ok().flatten() else {
            skipped += 1;
            continue;
        };
        let vm = JsValue::Object(vm);
        if vm2_slot::kind::is_codex_vm(&vm) {
            continue;
        }
        let owner = vm2_slot::owner::runtime_file_owner(&vm, env);
        let ctx = vm2_slot::kernel_config::KernelCtx {
            project_root: &root,
            env,
            routing_file: None,
            model_policy_models: models.as_ref(),
            process_arch: if cfg!(target_arch = "aarch64") {
                "arm64"
            } else {
                "x64"
            },
            dev_kvm: std::path::Path::new(concat!("/dev", "/kvm")).exists(),
            // Node slots are reached through their agent, not this host's vsock.
            vhost_vsock_usable: vm.get("node_id").is_none_or(|v| !v.truthy())
                && vm2_slot::kernel_config::host_vhost_vsock_usable(),
            crag_claude_version: vm2_hostports::slothost::DEFAULT_CRAG_CLAUDE_VERSION,
            host: vm2_slot::kernel_config::HostShape::default(),
            privilege: vm2_slot::runfiles::Privilege::current(),
        };
        let tz = vm
            .get("timezone")
            .and_then(JsValue::as_str)
            .map(str::to_owned);
        match vm2_slot::kernel_config::write_kernel_config(
            &vm2_slot::kernel_config::KernelCtx {
                host: slot_host_shape(&vm),
                ..ctx.clone()
            },
            &vm,
            None,
            &vm2_slot::kernel_config::KernelOpts {
                timezone: tz,
                routing: Some(routing_js.clone()),
                ..Default::default()
            },
            owner,
            &vm2_slot::util::SystemClock,
        ) {
            Ok(w) => {
                if w.changed {
                    updated += 1;
                }
            }
            Err(e) => {
                skipped += 1;
                tracing::error!(
                    target: "kernel_persona_sync_failed",
                    vm_id = %id,
                    error = %e,
                    "kernel_persona_sync_failed"
                );
            }
        }
    }
    json!({ "updated": updated, "skipped": skipped })
}

/// `reloadClaudeKernelsWhenIdle(routing, { idleOnly })`: queues idle reloads on running Claude
/// slots, skipping kernels whose `/health` already reports `gateway_policy_ready` when
/// `idle_only` is true.
pub async fn reload_claude_kernels_when_idle(
    slots: &SlotPlane,
    host: &HostPlane,
    routing: &Value,
    idle_only: bool,
) -> f64 {
    let Some(idle) = slots.runtime.idle_reload.get().cloned() else {
        return 0.0;
    };
    let _ = routing;
    let root = slots.project_root.to_string_lossy().into_owned();
    let client = KernelClient::default();
    let mut waits = Vec::new();
    for (_, rec) in vm2_slot::vm_file::scan_vm_records(&slots.vm_store.vms_dir()).0 {
        let vm = JsValue::Object(rec.clone());
        if vm2_slot::kind::is_codex_vm(&vm)
            || vm.get("status").and_then(JsValue::as_str) != Some("running")
        {
            continue;
        }
        if idle_only {
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            let p = vm2_slot::naming::slot_paths(&root, &id, &vm, &host.env);
            let token = std::fs::read_to_string(&p.token)
                .ok()
                .map(|t| t.trim().to_owned());
            let health = client
                .health(
                    std::path::Path::new(&vm2_slot::naming::slot_kernel_socket(&vm, &p)),
                    token.as_deref(),
                    std::time::Duration::from_millis(800),
                )
                .await
                .ok();
            if gateway_policy_ready(health.as_ref()) {
                continue;
            }
        }
        waits.push(idle.request(rec, false, None));
    }
    let mut ok = 0.0;
    for rx in waits {
        if let Ok(r) = rx.await {
            if r.get("ok") == Some(&Value::Bool(true)) {
                ok += 1.0;
            }
        }
    }
    ok
}

// ----------------------------------------------------------------------------- tiers

/// Slot files + account rows touched by tier/session-slot writers.
pub trait TierWorld {
    fn summaries(&self) -> Vec<Value>;
    fn raw(&self, id: &str) -> Option<Value>;
    fn patch_policy(&self, id: &str, f: &(dyn Fn(&mut Map<String, Value>) + Sync))
    -> Option<Value>;
    fn account(&self, id: &str) -> Option<Map<String, Value>>;
    fn accounts(&self) -> Vec<Map<String, Value>>;
    fn save_account(&self, acc: Map<String, Value>);
    fn set_max_rpm(&self, id: &str, vm_id: &str, n: f64, override_: bool);
}

pub mod tiers {
    use super::TierWorld;
    use serde_json::{Map, Value, json};
    use std::collections::HashSet;

    fn num(v: Option<&Value>) -> f64 {
        match v {
            Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
            Some(Value::String(s)) => {
                let t = s.trim();
                if t.is_empty() {
                    0.0
                } else {
                    t.parse().unwrap_or(f64::NAN)
                }
            }
            Some(Value::Bool(b)) => f64::from(u8::from(*b)),
            Some(Value::Null) => 0.0,
            _ => f64::NAN,
        }
    }

    fn json_num(n: f64) -> Value {
        if n.fract() == 0.0 && n.abs() < 9.0e15 {
            Value::from(n as i64)
        } else {
            Value::from(n)
        }
    }

    fn truthy(v: Option<&Value>) -> bool {
        match v {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
            Some(Value::String(s)) => !s.is_empty(),
            _ => true,
        }
    }

    fn str_of(v: Option<&Value>) -> String {
        match v {
            Some(Value::String(s)) => s.clone(),
            None | Some(Value::Null) => String::new(),
            Some(other) => other.to_string(),
        }
    }

    fn path<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a Value> {
        let mut cur = v;
        for k in keys {
            cur = cur.get(*k)?;
        }
        Some(cur)
    }

    fn is_codex(v: &Value) -> bool {
        vm2_slot::kind::is_codex_vm(&vm2_slot::json_bridge::from_serde(v))
    }

    pub fn resolve_tier_key(t: &str) -> &'static str {
        match t.to_lowercase().as_str() {
            "pro" => "pro",
            "max" => "max",
            _ => "default",
        }
    }

    pub fn account_tier_key(acc: Option<&Value>) -> &'static str {
        let t = acc
            .and_then(|a| path(a, &["unified", "account_tier"]))
            .filter(|v| truthy(Some(v)))
            .or_else(|| acc.and_then(|a| a.get("account_tier")));
        resolve_tier_key(&str_of(t))
    }

    pub fn vm_tier_key(w: &dyn TierWorld, vm: &Value) -> &'static str {
        let key = vm2_schedcfg::claude::resolve_account_session_key(vm);
        let id = str_of(vm.get("id"));
        let acc = vm2_sched_helpers::claude::lookup(&key, &id, |k| w.account(k).map(Value::Object));
        let stored = [
            vm.get("account_tier"),
            path(vm, &["claude", "account_tier"]),
        ]
        .into_iter()
        .find(|v| truthy(*v))
        .flatten();
        let stored = str_of(stored).to_lowercase();
        if !truthy(path(vm, &["claude", "has_access"]))
            && !truthy(vm.get("has_token"))
            && stored != "pro"
            && stored != "max"
        {
            return account_tier_key(acc.as_ref());
        }
        vm2_schedcfg::tier::resolve_slot_tier(vm, acc.as_ref())
    }

    fn policy_of(vm: &Option<Value>) -> Option<&Map<String, Value>> {
        vm.as_ref()
            .and_then(|v| v.get("policy"))
            .and_then(Value::as_object)
    }

    pub fn apply_vm_rpm(w: &dyn TierWorld, id: &str, n: f64, override_: bool) -> Option<Value> {
        let value = if n.is_nan() { 0.0 } else { n }.clamp(0.0, 1e6);
        let vm = w.patch_policy(id, &|p| {
            p.insert("maxRpm".into(), json_num(value));
            p.insert("rpmOverride".into(), Value::Bool(override_));
        })?;
        if !is_codex(&vm) && truthy(vm.get("claude")) {
            let acc = vm2_schedcfg::claude::resolve_account_session_key(&vm);
            w.set_max_rpm(&acc, id, value, override_);
        }
        Some(vm)
    }

    fn push_skip(skip: &mut Vec<String>, vm: &Value, with_claude: bool) {
        skip.push(str_of(vm.get("id")));
        if truthy(vm.get("account_uuid")) {
            skip.push(str_of(vm.get("account_uuid")));
        }
        if with_claude && truthy(path(vm, &["claude", "account_uuid"])) {
            skip.push(vm2_schedcfg::claude::resolve_account_session_key(vm));
        }
    }

    fn idx(key: &str) -> usize {
        match key {
            "pro" => 1,
            "max" => 2,
            _ => 0,
        }
    }

    pub fn apply_routing_tier_rpm(w: &dyn TierWorld, tiers: &Value) -> Value {
        let policies = vm2_panel::routing::config::normalize_tiers(Some(tiers));
        let mut skip = Vec::new();
        let mut counts = [0u64; 4];
        for vm in w.summaries() {
            if is_codex(&vm) {
                push_skip(&mut skip, &vm, false);
                continue;
            }
            let id = str_of(vm.get("id"));
            let stored = w.raw(&id);
            let pol = policy_of(&stored);
            if truthy(pol.and_then(|p| p.get("rpmOverride"))) {
                push_skip(&mut skip, &vm, true);
                counts[3] += 1;
                continue;
            }
            let key = vm_tier_key(w, &vm);
            let mr = path(&policies, &[key, "max_rpm"]).filter(|v| !v.is_null());
            let next = mr.map_or(0.0, |v| num(Some(v)));
            let cur = if pol.is_some_and(|p| p.contains_key("maxRpm")) {
                num(pol.and_then(|p| p.get("maxRpm")))
            } else {
                f64::NAN
            };
            if cur == next {
                continue;
            }
            if apply_vm_rpm(w, &id, next, false).is_some() {
                counts[idx(key)] += 1;
            } else {
                counts[3] += 1;
                push_skip(&mut skip, &vm, true);
            }
        }
        apply_tier_rpm(w, &policies, &skip);
        let mut applied = Map::new();
        for (i, k) in ["default", "pro", "max", "skipped"].iter().enumerate() {
            applied.insert((*k).into(), json!(counts[i]));
        }
        Value::Object(applied)
    }

    pub fn apply_tier_rpm(w: &dyn TierWorld, policies: &Value, skip: &[String]) {
        let skip: HashSet<&str> = skip.iter().map(String::as_str).collect();
        for mut a in w.accounts() {
            let aid = str_of(a.get("account_id"));
            let vid = str_of(a.get("vm_id"));
            if skip.contains(aid.as_str())
                || (a.get("vm_id").is_some_and(|v| !v.is_null()) && skip.contains(vid.as_str()))
                || truthy(a.get("rpm_override"))
            {
                continue;
            }
            let key = account_tier_key(Some(&Value::Object(a.clone())));
            let raw = num(path(policies, &[key, "max_rpm"]));
            let v = if raw.is_nan() { 0.0 } else { raw }.clamp(0.0, 1e6);
            if num(a.get("max_rpm")) == v {
                continue;
            }
            a.insert("max_rpm".into(), json_num(v));
            w.save_account(a);
        }
    }
}

/// [`TierWorld`] over slot files (`SlotLifecycle::patch_record`) and `P6Runtime.accounts`.
pub struct ProcessTierWorld(pub Arc<P6Runtime>, pub Value);

impl TierWorld for ProcessTierWorld {
    fn summaries(&self) -> Vec<Value> {
        let records: Vec<Value> =
            vm2_slot::vm_file::scan_vm_records(&self.0.slots.vm_store.vms_dir())
                .0
                .into_iter()
                .map(|(_, vm)| to_serde(&JsValue::Object(vm)))
                .collect();
        vm2_schedcfg::list_vms(&records, &self.1, vm2_jscompat::time::now_millis())
    }

    fn raw(&self, id: &str) -> Option<Value> {
        self.0
            .slots
            .vm_store
            .read(id)
            .ok()
            .flatten()
            .map(|o| to_serde(&JsValue::Object(o)))
    }

    fn patch_policy(
        &self,
        id: &str,
        f: &(dyn Fn(&mut Map<String, Value>) + Sync),
    ) -> Option<Value> {
        let lifecycle = self.0.slots.lifecycle.clone();
        let id = id.to_owned();
        let apply = |vm: &mut JsObject| {
            let mut pol = match vm.get("policy").map(to_serde) {
                Some(Value::Object(m)) => m,
                _ => Map::new(),
            };
            f(&mut pol);
            vm.set("policy", from_serde(&Value::Object(pol)));
            vm2_slot::vm_file::Patch::Mutated
        };
        let fut = async move { lifecycle.patch_record(&id, apply).await };
        match block(fut) {
            Some(Ok(Some(vm))) => Some(to_serde(&JsValue::Object(vm))),
            Some(Err(e)) => {
                tracing::warn!(error = %e, "[routing] slot policy write failed");
                None
            }
            _ => None,
        }
    }

    fn account(&self, id: &str) -> Option<Map<String, Value>> {
        self.0.accounts.get(id)
    }

    fn accounts(&self) -> Vec<Map<String, Value>> {
        self.0.accounts.list()
    }

    fn save_account(&self, acc: Map<String, Value>) {
        self.0.accounts.save(acc);
    }

    fn set_max_rpm(&self, id: &str, vm_id: &str, n: f64, override_: bool) {
        self.0.accounts.set_max_rpm(id, Some(vm_id), n, override_);
    }
}

// ----------------------------------------------------------------------------- settings → gate

/// Panel write paths that can change the review gate's compiled `GateConfig`.
pub fn gate_settings_path(path: &str) -> bool {
    [
        "/api/panel/jev-intercept",
        "/api/panel/refusal-guards",
        "/api/panel/refusal-device-blocks",
        "/api/panel/refusal-session-blocks",
        "/api/panel/distill",
        "/api/panel/risk",
        "/api/panel/settings",
        "/api/panel/policy",
    ]
    .iter()
    .any(|p| path == *p || path.starts_with(&format!("{p}/")))
}

/// Synchronously refresh `GatewayStore::risk`, reload `config/distill-rules.json` from disk, and
/// unconditionally rebuild `Vm2RiskEngine`'s compiled `GateConfig`.
pub async fn rebuild_gate(gateway_store: &GatewayStore, risk_engine: &Vm2RiskEngine) {
    if let Err(e) = gateway_store.risk.refresh_all().await {
        tracing::warn!(error = %e, "[hot] risk snapshot refresh failed");
    }
    risk_engine.reload_distill_rules_from_disk();
}

/// `MutationObserver` wrapper that rebuilds `Vm2RiskEngine`'s `GateConfig` synchronously after
/// panel mutations to risk / refusal / JEV / distill / settings routes.
pub struct GateRebuild {
    pub inner: Arc<dyn vm2_panel::services::MutationObserver>,
    pub gateway_store: Arc<GatewayStore>,
    pub risk_engine: Arc<Vm2RiskEngine>,
    pub store: Option<vm2_store::Store>,
    sync_lock: Arc<tokio::sync::Mutex<()>>,
    pub rebuilds: AtomicU64,
}

impl GateRebuild {
    pub fn new(
        inner: Arc<dyn vm2_panel::services::MutationObserver>,
        gateway_store: Arc<GatewayStore>,
        risk_engine: Arc<Vm2RiskEngine>,
    ) -> Self {
        Self {
            inner,
            gateway_store,
            risk_engine,
            store: None,
            sync_lock: Arc::new(tokio::sync::Mutex::new(())),
            rebuilds: AtomicU64::new(0),
        }
    }

    pub fn with_store(mut self, store: vm2_store::Store) -> Self {
        self.store = Some(store);
        self
    }
}

async fn sync_distill_and_rebuild_gate(
    sync_lock: Arc<tokio::sync::Mutex<()>>,
    store: Option<vm2_store::Store>,
    gw: Arc<GatewayStore>,
    re: Arc<Vm2RiskEngine>,
) {
    // Serialize distill-file -> legacy PG sync + gate rebuild so concurrent panel writes
    // never overwrite a newer PG override row with an older disk snapshot.
    let _guard = sync_lock.lock().await;
    if let Some(st) = store {
        if let Ok(Some(_)) = st.settings().get("distill_rules").await {
            if let Some(disk_json) = re.read_disk_distill_rules_json() {
                let _ = st.settings().set("distill_rules", &disk_json).await;
            }
        }
    }
    rebuild_gate(&gw, &re).await;
}

impl vm2_panel::services::MutationObserver for GateRebuild {
    fn on_mutation(
        &self,
        method: &str,
        path: &str,
        plan: Option<&vm2_panel::mutation::MutationPlan>,
        sync_scheduler: bool,
    ) {
        self.inner.on_mutation(method, path, plan, sync_scheduler);
        if !gate_settings_path(path) {
            return;
        }
        let sync_store = (method == "PUT" && path == "/api/panel/distill")
            .then(|| self.store.clone())
            .flatten();
        let lock = Arc::clone(&self.sync_lock);
        let gw = Arc::clone(&self.gateway_store);
        let re = Arc::clone(&self.risk_engine);
        let lock_fb = Arc::clone(&lock);
        let st_fb = sync_store.clone();
        let gw_fb = Arc::clone(&gw);
        let re_fb = Arc::clone(&re);
        if block(sync_distill_and_rebuild_gate(lock, sync_store, gw, re)).is_none() {
            tokio::spawn(sync_distill_and_rebuild_gate(lock_fb, st_fb, gw_fb, re_fb));
        }
        self.rebuilds.fetch_add(1, Ordering::AcqRel);
    }
}

// ----------------------------------------------------------------------------- backup restore

/// Hot-reload hook executed after backup restore replaces `routing.json` and settings rows.
pub struct RestoreHot {
    pub routing: Arc<RoutingRuntime>,
    pub hooks: Arc<ProcessRoutingHooks>,
    pub retention: Arc<Retention>,
    pub gateway_store: Arc<GatewayStore>,
    pub risk_engine: Arc<Vm2RiskEngine>,
}

impl RestoreHot {
    pub async fn restored(&self) {
        match vm2_panel::routing::config::load_vendor_routing(&self.routing.path) {
            Ok(doc) => {
                let store = vm2_store::Store::from_gateway(&self.gateway_store);
                if let Err(err) = store
                    .scheduler_pools()
                    .freeze_mixed_defaults(&doc["mixed_pool_defaults"])
                    .await
                {
                    tracing::warn!(error=%err,"failed to materialize restored mixed pool defaults");
                }
                self.routing.replace_for_test(doc.clone());
                self.hooks.scheduler_reload(&doc, &Value::Null);
                if let (Some(u), Some(l)) = (&self.routing.usage, doc.get("logging")) {
                    if let Some(m) = l.get("mode").and_then(Value::as_str) {
                        u.set_mode(m);
                    }
                    if l.get("muted_error_classes").is_some() {
                        u.set_muted(vm2_core::errors::class::resolve_muted_error_classes(
                            l.get("muted_error_classes"),
                        ));
                    }
                }
                self.retention
                    .set_config(&RetentionConfig::logging_patch(doc.get("logging")));
            }
            Err(e) => tracing::warn!(error = %e, "[backup-restore] routing reload failed"),
        }
        rebuild_gate(&self.gateway_store, &self.risk_engine).await;
    }
}

/// A routing save's `usage_probe` reaches the monitor as config only. The leader job
/// `usage-probe-monitor` (`cp_wire::jobs::register_usage_probe`) owns the periodic pass and
/// re-reads routing every tick; restarting the monitor's own timer here would add a second
/// driver that runs on every node, leader or not (Node runs the monitor in the leader block
/// only), and keeps running after this node is demoted.
fn apply_usage_probe_config(
    monitor: &vm2_oauth::usage_monitor::UsageProbeMonitor,
    cfg: &Value,
) -> vm2_oauth::usage_monitor::UsageProbeConfig {
    monitor.set_config(Some(cfg), false)
}

#[cfg(test)]
mod usage_probe_hook_tests {
    use super::*;
    use vm2_oauth::usage_monitor::{UsageMonitorHost, UsageProbeMonitor};

    struct NoSlots;

    #[async_trait]
    impl UsageMonitorHost for NoSlots {
        async fn list_vms(&self) -> Vec<Value> {
            Vec::new()
        }
        fn account_for_vm(&self, _: &Value) -> Option<Value> {
            None
        }
        fn is_active(&self, _: &Value, _: Option<&Value>) -> bool {
            false
        }
        fn reconcile(&self, _: &Value, _: Option<&Value>) {}
        async fn probe_one(&self, _: &Value) -> Value {
            json!({ "ok": true })
        }
        fn ipv6_enabled(&self) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn routing_save_updates_usage_probe_config_without_a_second_timer() {
        let monitor = UsageProbeMonitor::new(Arc::new(NoSlots), None, None);
        let cfg = json!({ "enabled": true, "interval_sec": 45, "stale_sec": 120 });
        let applied = apply_usage_probe_config(&monitor, &cfg);
        assert!(applied.enabled);
        assert_eq!(monitor.config().interval_sec, 45);
        assert_eq!(monitor.config().stale_sec, 120);
        assert!(
            !monitor.running(),
            "the leader job owns the periodic pass; the routing hook must not start a timer"
        );
    }
}

#[cfg(test)]
mod phase3_risk_pg_tests {
    use super::*;
    use axum::body::Body;
    use http::{Method as HttpMethod, Request, StatusCode};
    use http_body_util::BodyExt as _;
    use tower::ServiceExt as _;
    use vm2_panel::p5::{NoModelLister, NoScopeVms, P5Deps};
    use vm2_panel::store::{PgSessions, PgSettings, PgUsers};
    use vm2_panel::{Env as PanelEnv, PanelConfig, PanelStateBuilder};

    use gateway_store::test_pg_url;

    async fn call_panel(
        app: &axum::Router,
        method: HttpMethod,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", "Bearer sk-test-admin");
        let req_body = match body {
            Some(v) => {
                builder = builder.header("content-type", "application/json");
                Body::from(serde_json::to_vec(&v).unwrap())
            }
            None => Body::empty(),
        };
        let resp = app
            .clone()
            .oneshot(builder.body(req_body).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let val: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, val)
    }

    #[tokio::test]
    async fn pg_panel_refusal_guards_and_dynamic_rules_roundtrip() {
        let Some(base_url) = test_pg_url() else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        let schema = format!(
            "risk_p3_{}_{}",
            std::process::id(),
            crate::cp_routes::CpRoutesState::now_ms() % 1_000_000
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
        let store_cfg = gateway_store::StoreConfig {
            database_url: Some(url.clone()),
            ..Default::default()
        };
        let opts = vm2_store::migrations::MigrateOptions {
            source: vm2_store::migrations::MigrationSource::Embedded,
            lock_scope: vm2_store::migrations::LockScope::Schema,
            ..Default::default()
        };
        vm2_store::migrations::apply_migrations(&store_cfg, &opts)
            .await
            .expect("migrate test schema");

        let pool = gateway_store::build_pg_pool(&url, 4).expect("schema pool");
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let builtins = Arc::new(vm2_review::jev::builtins::JevBuiltins::fallback_graceful());
        let risk_store = gateway_store::vm2_risk_repo::Vm2RiskStore::new(
            gateway_store::StoreDatabase::Postgres(pool.clone()),
            Arc::new(gateway_store::GatewayCache::new(
                gateway_store::GatewayCacheConfig::default(),
            )),
        );
        let risk = Arc::new(vm2_risk::writer::RiskWriter::start(
            risk_store,
            Arc::new(vm2_risk::index::RiskIndex::new()),
        ));
        let p5 = Arc::new(P5Deps {
            store: store.clone(),
            risk,
            jev_builtins: Arc::clone(&builtins),
            jev: None,
            jev_models: Arc::new(NoModelLister),
            scope_vms: Arc::new(NoScopeVms),
            refusal_env_flag: None,
            config_root: std::env::temp_dir(),
            backup: None,
            routing: None,
            notify: None,
            distill_factory: None,
            evidence: None,
        });

        let env = PanelEnv::from_pairs([
            ("KIN_ADMIN_USER", "admin"),
            ("KIN_ADMIN_PASSWORD", "testpass"),
            ("KIN_API_KEY", "sk-test-admin"),
        ]);
        let state = PanelStateBuilder::new(
            PanelConfig::from_env(env),
            Arc::new(PgSettings::new(pool.clone())),
            Arc::new(PgUsers::new(pool.clone())),
            Arc::new(PgSessions::new(pool.clone())),
        )
        .p5(p5)
        .build();
        let app = vm2_panel::app::panel_app(state);

        // Insert a seeded risk_dynamic_rules row (distinct_principals is INTEGER / INT4)
        let pg = pool.get().await.expect("schema conn");
        pg.execute(
            "INSERT INTO risk_dynamic_rules (
                rule_id, category, source_kind, status, phrases_json,
                confidence, distinct_principals, hit_count, shadow_hit_count,
                created_at, updated_at
             ) VALUES ('dyn_seed_1', 'malicious', 'cluster_3a', 'shadow', '[\"seed attack phrase\"]', 0.91, 3, 2, 5, '2026-12-18T10:00:00.000Z', '2026-12-18T10:00:00.000Z')",
            &[],
        )
        .await
        .expect("seed dynamic rule");

        // 1. GET /api/panel/refusal-guards reads dynamic_rules without INT4/INT8 panic
        let (st, guards_body) =
            call_panel(&app, HttpMethod::GET, "/api/panel/refusal-guards", None).await;
        assert_eq!(st, StatusCode::OK, "guards_body={guards_body}");
        assert_eq!(guards_body["data"]["dynamic_rules_count"], 1);
        assert_eq!(
            guards_body["data"]["dynamic_rules"][0]["distinct_principals"],
            3
        );
        assert_eq!(
            guards_body["data"]["risk_audit"]["auto_backfill_enabled"],
            true
        );

        // 2. POST /api/panel/risk/dynamic-rules (create -> set_status -> delete -> clear)
        let (st, created) = call_panel(
            &app,
            HttpMethod::POST,
            "/api/panel/risk/dynamic-rules",
            Some(json!({
                "op": "create",
                "category": "distill",
                "phrases": ["synthetic distill signature"],
                "status": "active"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "created={created}");
        assert_eq!(created["data"]["dynamic_rules_count"], 2);

        let (st, updated) = call_panel(
            &app,
            HttpMethod::POST,
            "/api/panel/risk/dynamic-rules",
            Some(json!({
                "op": "set_status",
                "rule_id": "dyn_seed_1",
                "status": "active"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "updated={updated}");
        assert!(
            updated["data"]["dynamic_rules"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["rule_id"] == "dyn_seed_1" && r["status"] == "active")
        );

        let (st, deleted) = call_panel(
            &app,
            HttpMethod::POST,
            "/api/panel/risk/dynamic-rules",
            Some(json!({ "op": "delete", "rule_id": "dyn_seed_1" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "deleted={deleted}");
        assert_eq!(deleted["data"]["dynamic_rules_count"], 1);

        let (st, cleared) = call_panel(
            &app,
            HttpMethod::POST,
            "/api/panel/risk/dynamic-rules",
            Some(json!({ "op": "clear", "confirm": true })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "cleared={cleared}");
        assert_eq!(cleared["data"]["dynamic_rules_count"], 0);

        // 3. POST /api/panel/refusal-device-blocks & POST /api/panel/refusal-session-blocks
        let (st, dev_ban) = call_panel(
            &app,
            HttpMethod::POST,
            "/api/panel/refusal-device-blocks",
            Some(json!({ "device_id": "dev_p3_1", "duration_minutes": 15, "reason": "test ban" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "dev_ban={dev_ban}");
        assert_eq!(dev_ban["data"]["device_count"], 1);

        let (st, sess_ban) = call_panel(
            &app,
            HttpMethod::POST,
            "/api/panel/refusal-session-blocks",
            Some(json!({ "session_id": "sess_p3_1", "duration_minutes": 0, "reason": "perm ban" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "sess_ban={sess_ban}");
        assert_eq!(sess_ban["data"]["session_count"], 1);

        // 4. GET /api/panel/risk/aggregated-logs
        pg.execute(
            "INSERT INTO usage_logs (
                id, request_id, created_at, model, status, via, final_state,
                error_code, error_message, inbound_device_id, session_id
             ) VALUES ('u_p3_1', 'req_p3_1', '2026-12-18T10:05:00.000Z', 'claude-sonnet-4-6', 400, 'hard-regex', 'policy_blocked', 'policy_blocked', '请求被协议拦截: 提示词注入', 'dev_p3_1', 'sess_p3_1')",
            &[],
        )
        .await
        .expect("seed usage log");

        let (st, logs) = call_panel(
            &app,
            HttpMethod::GET,
            "/api/panel/risk/aggregated-logs?since=2026-12-18T00:00:00.000Z&source=tier2",
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "logs={logs}");
        assert_eq!(logs["data"]["total_events"], 1);
        assert_eq!(logs["data"]["clusters"][0]["device_id"], "dev_p3_1");
        assert_eq!(logs["data"]["clusters"][0]["device_ban"]["active"], true);
        assert_eq!(logs["data"]["clusters"][0]["session_ban"]["active"], true);

        drop(pg);
        pool.close();
        let _ = admin
            .get()
            .await
            .expect("admin conn drop")
            .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .await;
    }
}

#[cfg(test)]
mod kernel_sync_host_tests {
    use super::*;

    #[test]
    fn routing_rewrite_keeps_the_baked_cli_of_node_slots() {
        let bins = |vm: Value| slot_host_shape(&from_serde(&vm)).bins.map(|(cli, _)| cli);
        assert_eq!(
            bins(json!({ "runtime_type": "kvm", "node_id": "node-1" })).as_deref(),
            Some("/opt/kin-live/cli-node")
        );
        assert_eq!(bins(json!({ "runtime_type": "kvm" })), None);
        assert_eq!(bins(json!({ "runtime_type": "kvm", "node_id": "" })), None);
    }
}

#[cfg(test)]
mod tier_skip_tests {
    use super::*;
    use std::sync::Mutex;

    struct UnpatchedVmTierWorld {
        saved: Mutex<Vec<Map<String, Value>>>,
    }

    impl UnpatchedVmTierWorld {
        fn new() -> Self {
            Self {
                saved: Mutex::new(Vec::new()),
            }
        }
    }

    impl TierWorld for UnpatchedVmTierWorld {
        fn summaries(&self) -> Vec<Value> {
            vec![json!({
                "id": "claude-ghost",
                "claude": { "account_uuid": "acc-claude-ghost" },
            })]
        }

        fn raw(&self, _id: &str) -> Option<Value> {
            None
        }

        fn patch_policy(
            &self,
            _id: &str,
            _f: &(dyn Fn(&mut Map<String, Value>) + Sync),
        ) -> Option<Value> {
            None
        }

        fn account(&self, _id: &str) -> Option<Map<String, Value>> {
            None
        }

        fn accounts(&self) -> Vec<Map<String, Value>> {
            let mut acc = Map::new();
            acc.insert("account_id".into(), json!("acc-claude-ghost"));
            acc.insert("max_concurrency".into(), json!(1));
            acc.insert("max_rpm".into(), json!(10));
            vec![acc]
        }

        fn save_account(&self, acc: Map<String, Value>) {
            self.saved.lock().unwrap().push(acc);
        }

        fn set_max_rpm(&self, _id: &str, _vm_id: &str, _n: f64, _override: bool) {}
    }

    #[test]
    fn tier_bulk_apply_counts_unpatched_vm_as_skipped_and_protects_account() {
        let world = UnpatchedVmTierWorld::new();
        let rpm_applied =
            tiers::apply_routing_tier_rpm(&world, &json!({ "default": { "max_rpm": 60 } }));
        assert_eq!(
            rpm_applied,
            json!({ "default": 0, "pro": 0, "max": 0, "skipped": 1 })
        );

        assert!(
            world.saved.lock().unwrap().is_empty(),
            "accounts linked to an unpatched VM must stay skipped without tier overwrite"
        );
    }
}

#[cfg(test)]
mod reset_priority_tests {
    use super::*;

    #[test]
    fn any_vendor_switch_changes_the_flags() {
        let with = |vendor: &str| {
            let mut doc = json!({ "vendors": {
                "anthropic": { "scheduler": {} },
                "openai": { "scheduler": {} },
                "google": { "scheduler": {} },
            }});
            doc["vendors"][vendor]["scheduler"]["reset_priority"] = json!(false);
            reset_priority_flags(&doc)
        };
        assert_eq!(reset_priority_flags(&json!({ "vendors": {} })), [true; 3]);
        assert_eq!(with("anthropic"), [false, true, true]);
        assert_eq!(with("openai"), [true, false, true]);
        assert_eq!(with("google"), [true, true, false]);
        assert_eq!(
            reset_priority_flags(&json!({ "pool": { "reset_priority": false } })),
            [false; 3]
        );
    }
}
