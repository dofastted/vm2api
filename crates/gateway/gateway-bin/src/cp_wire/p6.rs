//! P6 slot-route runtimes, the cluster migration runner, and the backup restore hook.
//!
//! Ported from `vm2d/src/wire/p6.rs` onto `kin-gateway`'s shared `SchedulerEngine`,
//! `GatewayStore`, `PolicyStore`, `GptPolicyCache`, and `HostCredentialsService`:
//! - [`HostPatchRuntime`]: implements `SlotPatchRuntime` with real `resolve_model` (delegated to
//!   `PolicyStore` + `GptPolicyCache`), real `sync_auth_scheme` (updates slot worker credentials
//!   under `RefreshCoordinator::with_slot_turn` and pushes via `HostCredentialsService`),
//!   `project_kernel_config`, `push_live_timezone`, `timezone_from_exit`, `proxy_row`, AFO,
//!   supplier tags, and scheduler resync.
//! - [`HoldsMigrationWatchdog`] + [`EngineDrain`] + [`migrations`]: `VmStoreMigrations` over
//!   `NodeMigrationOps` + `LifecycleBootPort` (falling back to `UnwiredMigrations` when the
//!   cluster node runtime is absent).
//! - [`FullReload`]: `backupService.onRestored` — reloads proxy pool, host stores, kernel routing,
//!   slot mirror, `vm2-store` + `GatewayStore` Redis/L1 caches, `RoutingRuntime`, and resyncs
//!   scheduler topology.

use crate::cp_routes::codex_cred_runtime::GptPolicyCache;
use crate::cp_wire::host::HostPlane;
use crate::cp_wire::slots::{ResyncCallback, SlotPlane};
use scheduler_core::SchedulerEngine;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use vm2_catalog::PolicyStore;
use vm2_hostports::credentials::HostCredentialsService;
use vm2_hostports::egress::VmEgress as _;
use vm2_panel::routing::RoutingRuntime;
use vm2_slot::exit_control::SlotRecords as _;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};

/// P6 `SlotPatchRuntime` wired to `HostPlane`, `PolicyStore`, `GptPolicyCache`, and
/// `HostCredentialsService`.
pub struct HostPatchRuntime {
    pub host: Arc<HostPlane>,
    pub slots: Arc<SlotPlane>,
    pub proxies: Arc<vm2_panel::handlers::proxies::ProxyService>,
    pub store: vm2_store::Store,
    pub policy_store: Arc<PolicyStore>,
    pub gpt_policy: Arc<GptPolicyCache>,
    pub credentials: Arc<HostCredentialsService>,
    pub on_resync: ResyncCallback,
}

impl HostPatchRuntime {
    /// `syncCodexProxyIdentityAndKernel({ vmId, proxyId })` (panel-routes.mjs:703) after a Codex
    /// slot's exit changed: `syncUnifiedIdentityNetwork` of `data/computers/<id>` (request IP and
    /// geo of the new exit, when the slot has a computer profile), then
    /// `upsertSharedCodexAccount` so the kernel's `AccountEnv` carries the new proxy. Both are
    /// warn-only like Node: the exit is already bound.
    async fn sync_codex_exit(&self, vm_id: &str, proxy_id: &str, row: Option<&JsObject>) {
        let dir = self
            .host
            .project_root
            .join("data")
            .join("computers")
            .join(vm_id)
            .to_string_lossy()
            .into_owned();
        if let Some(profile) = vm2_slot::identity::unified::read_computer_profile(&dir) {
            let fallback = self
                .slots
                .vm_store
                .read(vm_id)
                .ok()
                .flatten()
                .and_then(|v| v.get("proxy").cloned());
            let (geo, ip) = vm2_slot::exit::resolve_proxy_geo_and_ip(row, fallback.as_ref());
            let args = vm2_slot::identity::native::SyncNetworkArgs {
                computer_dir: Some(dir),
                existing_profile: Some(JsValue::Object(profile)),
                request_ip: ip.map(JsValue::from),
                proxy_geo: geo,
                persist: true,
                ..Default::default()
            };
            if let Err(e) = vm2_slot::identity::native::sync_unified_identity_network(
                &args,
                &vm2_jscompat::time::now_iso(),
                self.slots.identity.random.as_ref(),
            ) {
                tracing::warn!(vm_id, proxy_id, error = %e.message, "[codex-proxy-sync] syncUnifiedIdentityNetwork failed");
            }
        }
        let Some(vm) = self.slots.vm_store.read(vm_id).ok().flatten() else {
            return;
        };
        if let Err(e) = self
            .host
            .codex_supervisor
            .upsert_shared_codex_account(&to_serde(&JsValue::Object(vm)), &(self.host.routing)())
            .await
        {
            tracing::warn!(vm_id, proxy_id, error = %e, "[codex-proxy-sync] upsertSharedCodexAccount failed");
        }
    }

    fn resolve_in_policy_doc(doc: &Value, needle: &str, canonical: &str) -> Option<String> {
        let models = doc.get("models")?.as_object()?;
        for (id, entry) in models {
            if id.eq_ignore_ascii_case(needle) || id.eq_ignore_ascii_case(canonical) {
                return Some(id.clone());
            }
            if let Some(aliases) = entry.get("aliases").and_then(Value::as_array) {
                if aliases
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|a| a.eq_ignore_ascii_case(needle) || a.eq_ignore_ascii_case(canonical))
                {
                    return Some(id.clone());
                }
            }
        }
        None
    }

    async fn patch_schedule(
        &self,
        vm_id: &str,
        mutate: impl FnOnce(&mut JsObject, i64) -> bool + Send + 'static,
    ) {
        let now = vm2_jscompat::time::now_millis() as i64;
        let _ = self
            .slots
            .lifecycle
            .patch_record(vm_id, move |vm| {
                vm2_slot::schedule_state::migrate_schedule_record(vm);
                if mutate(vm, now) {
                    vm2_slot::vm_file::Patch::Mutated
                } else {
                    vm2_slot::vm_file::Patch::Skip
                }
            })
            .await;
    }

    async fn restore_schedulable_if_ready(&self, vm_id: &str, by: &str) {
        use vm2_slot::schedule_state as ss;
        self.patch_schedule(vm_id, |vm, now| {
            let reason = vm
                .get("schedule_hold")
                .and_then(|h| h.get("reason"))
                .and_then(JsValue::as_str);
            if reason != Some(ss::HOLD_MAINTENANCE) {
                return false;
            }
            ss::apply_clear_hold(vm, ss::HOLD_MAINTENANCE, None, now);
            true
        })
        .await;
        let has_cred = self
            .slots
            .vm_store
            .read(vm_id)
            .ok()
            .flatten()
            .is_some_and(|r| {
                crate::cp_wire::slotexec::has_schedulable_credential(
                    &self.host.project_root,
                    &to_serde(&JsValue::Object(r)),
                )
            });
        if !has_cred {
            self.patch_schedule(vm_id, |vm, now| {
                let same = vm
                    .get("unschedulable")
                    .and_then(|u| u.get("reason"))
                    .and_then(JsValue::as_str)
                    == Some("no_credential");
                !same && ss::apply_unschedulable(vm, "no_credential", None, now).is_ok()
            })
            .await;
            return;
        }
        let by_owned = by.to_owned();
        self.patch_schedule(vm_id, move |vm, now| {
            vm.get("unschedulable").is_some_and(JsValue::truthy)
                && ss::apply_clear_unschedulable(vm, &by_owned, now).is_ok()
        })
        .await;
    }

    async fn teardown_if_unused(&self, proxy_id: &str, pool_config: &JsObject) {
        if proxy_id.is_empty() || vm2_slot::naming::is_local_egress_id(proxy_id) {
            return;
        }
        let net_name = vm2_slot::naming::network_name(proxy_id);
        if self.proxies.egress.live() && !net_name.is_empty() {
            match self.host.egress.network(&net_name).await {
                Ok(Some(view)) => {
                    if !vm2_hostports::egress::slots_on_network(&view).is_empty() {
                        return;
                    }
                }
                Ok(None) => {}
                Err(_) => return,
            }
        }
        self.host
            .egress
            .stop_proxy(proxy_id, Some(pool_config))
            .await;
    }
}

#[async_trait::async_trait]
impl vm2_panel::handlers::slots::patch::SlotPatchRuntime for HostPatchRuntime {
    fn routing(&self) -> Value {
        (self.host.routing)()
    }

    fn account_limits_changed(&self, _vm: &Value) {
        (self.on_resync)("account_limits");
    }

    fn resolve_model(&self, model: &str) -> Option<String> {
        let needle = model.trim();
        if needle.is_empty() {
            return None;
        }
        let canonical = vm2_catalog::store::canonicalize_dotted_claude_id(needle);
        for id in self.policy_store.claude_catalog_ids() {
            if id.eq_ignore_ascii_case(needle) || id.eq_ignore_ascii_case(&canonical) {
                return Some(id);
            }
        }
        if let Some(hit) =
            Self::resolve_in_policy_doc(&self.policy_store.claude_doc(), needle, &canonical)
        {
            return Some(hit);
        }
        for id in self.policy_store.gemini_catalog_ids() {
            if id.eq_ignore_ascii_case(needle) {
                return Some(id);
            }
        }
        if let Some(hit) =
            Self::resolve_in_policy_doc(&self.policy_store.gemini_doc(), needle, needle)
        {
            return Some(hit);
        }
        self.gpt_policy
            .catalog_ids()
            .into_iter()
            .find(|id| id.eq_ignore_ascii_case(needle))
    }

    async fn sync_auth_scheme(&self, vm: &Value, scheme: &str) -> Result<(), String> {
        let id = vm
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "invalid vm id".to_owned())?;
        let slot_dir = self.host.project_root.join("vms").join(id);
        let home_dir = slot_dir.join("cli-home");
        let scheme_owned = scheme.trim().to_owned();
        let home_for_turn = home_dir.clone();
        self.slots
            .refresh
            .with_slot_turn(id, move || {
                if let Some(mut cred) =
                    vm2_oauth::credfile::read_worker_credential_file(&home_for_turn)
                {
                    if let Some(obj) = cred.as_object_mut() {
                        obj.insert("auth_scheme".into(), Value::String(scheme_owned));
                    }
                    let _ = vm2_oauth::credfile::write_worker_credential_file(
                        &home_for_turn,
                        &cred,
                        &vm2_oauth::credfile::WriteOptions::default(),
                    );
                }
            })
            .await;
        self.credentials.sync_slot_credentials(id, &slot_dir).await
    }

    async fn project_kernel_config(&self, vm: &Value) -> bool {
        if vm2_slot::kind::is_codex_vm(&from_serde(vm)) {
            self.host
                .codex_supervisor
                .reload_shared_request_limit(&(self.host.routing)())
                .await;
        }
        let ops = vm2_hostports::execution::HostInstallOps {
            deps: self.host.exec_deps.clone(),
            bind: false,
        };
        vm2_kernelops::install::InstallOps::write_kernel_config(&ops, vm).is_ok()
    }

    /// `pushLiveSlotTimezoneSync(projectRoot, vm, null, {})`: only a running custom KVM guest is
    /// touched; legacy 9p / Docker slots answer `not_custom_kvm` like Node.
    async fn push_live_timezone(&self, vm: &Value) {
        let r = vm2_slot::slot_agent::push_live_slot_timezone_sync(
            &self.host.project_root,
            &from_serde(vm),
            &self.host.env,
            &Default::default(),
            false,
            None,
            None,
        )
        .await;
        tracing::debug!(
            result = %vm2_slot::jscompat_local::json::stringify(&r),
            "[slot-timezone] live push"
        );
    }

    async fn timezone_from_exit(
        &self,
        vm_id: &str,
        persist: bool,
    ) -> Result<(String, bool), String> {
        let Some(rec) = self.slots.vm_store.read(vm_id).ok().flatten() else {
            return Err("vm_not_found".into());
        };
        let proxy_id = rec
            .get("proxy")
            .and_then(|p| p.get("id"))
            .map(JsValue::to_js_string)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "proxy_required".to_owned())?;
        let mut zone: Option<String> = {
            let ctl = self.proxies.ctl.lock().await;
            ctl.pool
                .rows()
                .iter()
                .find(|r| {
                    r.get("id").map(JsValue::to_js_string).as_deref() == Some(proxy_id.as_str())
                })
                .and_then(|r| {
                    r.get("geo")
                        .and_then(|g| g.get("timezone"))
                        .or_else(|| r.get("timezone"))
                        .map(JsValue::to_js_string)
                })
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        };
        if zone.is_none() {
            if let Some(probe) = self.slots.probe.get() {
                let v = probe.probe_by_id(&proxy_id).await;
                zone = v
                    .pointer("/geo/timezone")
                    .or_else(|| v.get("timezone"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
            }
        }
        let tz = zone.ok_or_else(|| "proxy_geo_unavailable".to_owned())?;
        let mut changed = false;
        if persist {
            let prev_tz = rec
                .get("timezone")
                .map(JsValue::to_js_string)
                .unwrap_or_default();
            if prev_tz != tz {
                let tz_set = tz.clone();
                let _ = self.slots.vm_store.patch(vm_id, move |r| {
                    r.set("timezone", tz_set.as_str());
                    r.set("timezone_source", "proxy_geo");
                    r.set("updated_at", vm2_jscompat::time::now_iso().as_str());
                    vm2_slot::vm_file::Patch::Mutated
                });
                changed = true;
            }
        }
        Ok((tz, changed))
    }

    async fn raise_memory(&self, vm: &Value, memory: &Value) -> Value {
        let JsValue::Object(vm_obj) = from_serde(vm) else {
            return json!({
                "ok": false,
                "code": "vm_not_found",
                "message": "vm not found",
            });
        };
        let requested = {
            let js = from_serde(memory);
            if js.truthy() {
                js.to_js_string()
            } else {
                String::new()
            }
        };
        let routing = from_serde(&self.routing());
        vm2_jobports::cgroup::raise_docker_slot_memory(
            self.host.docker.as_ref(),
            self.slots.lifecycle.as_ref(),
            &vm_obj,
            &requested,
            &routing,
        )
        .await
    }

    fn proxy_row(&self, proxy_id: &str) -> Option<Value> {
        let svc = self.proxies.clone();
        let id = proxy_id.to_owned();
        let run = move || {
            tokio::runtime::Handle::current().block_on(async move {
                let ctl = svc.ctl.lock().await;
                ctl.pool
                    .rows()
                    .iter()
                    .find(|r| {
                        r.get("id").map(JsValue::to_js_string).as_deref() == Some(id.as_str())
                    })
                    .map(|r| to_serde(&JsValue::Object(r.clone())))
            })
        };
        match tokio::runtime::Handle::try_current() {
            Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(run)
            }
            _ => None,
        }
    }

    async fn rebind_exit(
        &self,
        vm_id: &str,
        proxy_id: Option<&str>,
        degraded_switch: bool,
    ) -> Result<(), String> {
        let Some(vm) = self.slots.vm_store.read(vm_id).ok().flatten() else {
            return Err("vm_not_found".to_owned());
        };
        let vm_val = JsValue::Object(vm.clone());
        let is_node_slot = vm
            .get("node_id")
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string)
            .map(|s| s.trim().to_owned())
            .is_some_and(|s| !s.is_empty());
        if is_node_slot {
            return Err("remote_egress_unsupported".to_owned());
        }
        let uses_host_codex = vm2_slot::kind::uses_host_codex_runtime(&vm_val, &self.host.env);
        let is_codex = vm2_slot::kind::is_codex_vm(&vm_val);
        let was_running = vm.get("status").and_then(JsValue::as_str) == Some("running");
        let prev_proxy_id = vm2_slot::exit::bound_proxy_id(&vm_val);

        match proxy_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(pid) => {
                let (bound_id, bound_row, pool_config) = {
                    let mut ctl = self.proxies.write_pool().await;
                    if degraded_switch && !ctl.pool.allows_degraded_switch(pid) {
                        return Err("degraded_pool_changed".to_owned());
                    }
                    let out = ctl
                        .explicit_bind(pid, vm_id, "slot_patch")
                        .map_err(|e| e.to_string())?;
                    for audit in &out.audits {
                        (self.proxies.audit)(audit);
                    }
                    self.proxies
                        .persistence
                        .save(ctl.pool.rows(), &ctl.pool.config)
                        .await
                        .map_err(|e| format!("proxy_save_failed: {e}"))?;
                    let row = out.row.clone();
                    let id = row
                        .as_ref()
                        .and_then(|r| r.get("id"))
                        .map(JsValue::to_js_string)
                        .unwrap_or_else(|| pid.to_owned());
                    let cfg = ctl.pool.config.clone();
                    (id, row, cfg)
                };

                if !uses_host_codex {
                    let proxy_js = bound_row.clone().map(JsValue::Object).unwrap_or_else(|| {
                        JsValue::Object(JsObject::new().with("id", bound_id.as_str()))
                    });
                    if let Err(err) = self
                        .host
                        .egress
                        .ensure_proxy(&proxy_js, Some(&pool_config))
                        .await
                    {
                        tracing::warn!(
                            vm_id,
                            proxy_id = %bound_id,
                            error = %err,
                            "[slot-patch] ensure_proxy failed during exit rebind"
                        );
                    }
                }

                // Follow proxy geo timezone before reloading a running slot (unless pinned manually).
                let follow_tz =
                    pool_config.get("follow_proxy_timezone") != Some(&JsValue::Bool(false));
                if follow_tz {
                    if let Some(ref row) = bound_row {
                        let raw_tz = row
                            .get("geo")
                            .and_then(|g| g.get("timezone"))
                            .or_else(|| row.get("geo_timezone"))
                            .or_else(|| row.get("timezone"))
                            .map(JsValue::to_js_string)
                            .unwrap_or_default();
                        let tz = vm2_core::routing::tz::valid_timezone_str(&raw_tz);
                        if !tz.is_empty() {
                            let tz_set = tz.clone();
                            let _ = self
                                .slots
                                .lifecycle
                                .patch_record(vm_id, move |r| {
                                    if r.get("timezone_source").and_then(JsValue::as_str)
                                        == Some("manual")
                                        || r.get("timezone").and_then(JsValue::as_str)
                                            == Some(tz_set.as_str())
                                    {
                                        return vm2_slot::vm_file::Patch::Skip;
                                    }
                                    r.set("timezone", tz_set.as_str());
                                    r.set("timezone_source", "proxy_geo");
                                    vm2_slot::vm_file::Patch::Mutated
                                })
                                .await;
                        }
                    }
                }

                // `syncCodexProxyIdentityAndKernel` (panel-routes.mjs:703): the Codex slot's Linux
                // computer identity follows the new exit, and the shared kernel account is
                // re-registered with it (a stopped slot is not reloaded below).
                if is_codex {
                    self.sync_codex_exit(vm_id, &bound_id, bound_row.as_ref())
                        .await;
                }

                // Reload already-running local slot on its current serial queue (avoid `execute` deadlock).
                if was_running && self.proxies.egress.live() {
                    self.patch_schedule(vm_id, |vm, now| {
                        vm2_slot::schedule_state::apply_hold(
                            vm,
                            vm2_slot::schedule_state::HOLD_MAINTENANCE,
                            Some(JsValue::Object(
                                JsObject::new().with("tag", "proxy_rebind_worker_reload"),
                            )),
                            now,
                        )
                        .is_ok()
                    })
                    .await;
                    let reload_ok = self
                        .slots
                        .lifecycle
                        .run(vm_id, vm2_slot::lifecycle::SlotCmd::Reload)
                        .await
                        .is_ok();
                    if uses_host_codex {
                        if reload_ok {
                            self.restore_schedulable_if_ready(vm_id, "proxy_rebind")
                                .await;
                        }
                    } else {
                        let follows = self.host.egress.container_follows(vm_id, &bound_id).await;
                        if follows.get("ok") == Some(&Value::Bool(false)) {
                            self.patch_schedule(vm_id, |vm, now| {
                                vm2_slot::schedule_state::apply_hold(
                                    vm,
                                    vm2_slot::schedule_state::HOLD_MAINTENANCE,
                                    Some(JsValue::Object(
                                        JsObject::new().with("tag", "proxy_rebind_egress_stale"),
                                    )),
                                    now,
                                )
                                .is_ok()
                            })
                            .await;
                        } else if reload_ok {
                            self.restore_schedulable_if_ready(vm_id, "proxy_rebind")
                                .await;
                        }
                    }
                }

                if let Some(prev) = prev_proxy_id.as_deref().filter(|p| *p != bound_id.as_str()) {
                    let prev_empty = {
                        let ctl = self.proxies.ctl.lock().await;
                        ctl.pool
                            .pool
                            .row(prev)
                            .is_some_and(|r| vm2_slot::exit::bound_vm_ids_of(r).is_empty())
                    };
                    if prev_empty {
                        self.teardown_if_unused(prev, &pool_config).await;
                    }
                }

                (self.on_resync)("exit_rebind");
                Ok(())
            }
            None => {
                let (to_stop, pool_config) = {
                    let mut ctl = self.proxies.write_pool().await;
                    let pool_proxy_ids: Vec<String> = ctl
                        .pool
                        .rows()
                        .iter()
                        .filter(|r| {
                            vm2_slot::exit::bound_vm_ids_of(r)
                                .iter()
                                .any(|v| v == vm_id)
                        })
                        .filter_map(|r| r.get("id").map(JsValue::to_js_string))
                        .collect();
                    let mut to_stop = Vec::new();
                    let mut audits = Vec::new();
                    let mut unbound_via_controller = false;
                    for pid in pool_proxy_ids {
                        if let Ok(out) = ctl.explicit_unbind(&pid, Some(vm_id), "slot_patch") {
                            if !out.audits.is_empty() {
                                unbound_via_controller = true;
                            }
                            audits.extend(out.audits);
                            for action in out.egress {
                                if let vm2_slot::exit_control::EgressAction::Stop(stop_id) = action
                                {
                                    if !to_stop.contains(&stop_id) {
                                        to_stop.push(stop_id);
                                    }
                                }
                            }
                        }
                    }
                    if !unbound_via_controller && prev_proxy_id.is_some() {
                        ctl.pool.pool.unbind_vm(vm_id);
                        if let Some(mut cur_vm) = ctl.slots.get(vm_id) {
                            let from = prev_proxy_id.clone().unwrap_or_default();
                            vm2_slot::exit::apply_bind_vm_proxy(&mut cur_vm, None);
                            let now = (ctl.now_ms)();
                            let _ = vm2_slot::schedule_state::apply_unschedulable(
                                &mut cur_vm,
                                "proxy_required",
                                Some(JsValue::from(format!(
                                    "{}{from}",
                                    vm2_slot::exit_control::EXIT_RELEASED_PREFIX
                                ))),
                                now,
                            );
                            ctl.write_vm(vm_id, cur_vm, vm2_slot::exit::ExitChange::Explicit)
                                .map_err(|e| e.to_string())?;
                            let audit = vm2_slot::exit_control::ExitAudit {
                                vm_id: vm_id.to_owned(),
                                kind: "explicit_unbind",
                                from: prev_proxy_id.clone(),
                                to: None,
                                exit_changed: true,
                                actor: "slot_patch".to_owned(),
                                at_ms: now,
                                detail: String::new(),
                            };
                            ctl.audit.push(audit.clone());
                            audits.push(audit);
                        }
                    }
                    for audit in &audits {
                        (self.proxies.audit)(audit);
                    }
                    self.proxies
                        .persistence
                        .save(ctl.pool.rows(), &ctl.pool.config)
                        .await
                        .map_err(|e| format!("proxy_save_failed: {e}"))?;
                    (to_stop, ctl.pool.config.clone())
                };

                if is_codex {
                    let _ = self
                        .host
                        .codex_supervisor
                        .stop_codex_kernel_and_wait(vm_id)
                        .await;
                }
                for stop_id in to_stop {
                    self.teardown_if_unused(&stop_id, &pool_config).await;
                }
                (self.on_resync)("exit_rebind");
                Ok(())
            }
        }
    }

    fn user_exists(&self, id: &str) -> bool {
        crate::cp_wire::panel::ShopPgUsers(
            self.store
                .db()
                .pool(vm2_store::pool::PoolRole::Write)
                .clone(),
        )
        .exists_by_id(id)
    }

    fn afo_config(&self) -> Value {
        self.host.afo.get_config()
    }

    fn apply_supplier(&self, vm_id: &str, body: &Value, owner: Option<&str>) {
        let _ = self.host.p6().apply_supplier(vm_id, body, owner);
    }

    fn scheduler_changed(&self) {
        (self.on_resync)("slot_patch");
    }
}

// ----------------------------------------------------------------------------- migrations

/// Watchdog holds of a migration on `vm2_slotjobs::common::Holds`.
pub struct HoldsMigrationWatchdog(pub Arc<vm2_slotjobs::common::Holds>);

impl vm2_cluster::migration::MigrationWatchdog for HoldsMigrationWatchdog {
    fn hold(&self, vm_id: &str, tag: &str) {
        self.0.hold_now(vm_id, tag);
    }
    fn release(&self, vm_id: &str, tag: &str) {
        self.0.release(vm_id, tag);
    }
    fn reset(&self, _vm_id: &str) {}
}

/// In-flight requests of a slot from the shared `SchedulerEngine` (both Claude and Codex slots).
pub struct EngineDrain(pub Arc<SchedulerEngine>);

impl vm2_cluster::migration::DrainSource for EngineDrain {
    fn inflight(&self, vm_id: &str) -> Option<f64> {
        let claude = self.0.node_inflight(&format!("claude_vm:{vm_id}"));
        let codex = self.0.node_inflight(&format!("codex_vm:{vm_id}"));
        Some(f64::from(claude.saturating_add(codex)))
    }
}

/// `PanelState::migrations` gate sharing the same [`vm2_cluster::migration::Migrations`] registry
/// as [`vm2_panel::handlers::cluster_manager::VmStoreMigrations`].
pub struct VmStoreMigrationGate {
    pub store: Arc<vm2_slot::vm_file::VmStore>,
    pub registry: Arc<vm2_cluster::migration::Migrations>,
}

#[async_trait::async_trait]
impl vm2_panel::services::MigrationGate for VmStoreMigrationGate {
    async fn migration_busy(&self, vm_id: &str) -> bool {
        self.registry.busy(&self.store, vm_id)
    }
}

/// `MigrationRunner` for the cluster routes (`VmStoreMigrations` when cluster node runtime is
/// present, falling back to `UnwiredMigrations`).
pub fn migrations(
    plane: &SlotPlane,
    engine: Arc<SchedulerEngine>,
    routing: Arc<dyn Fn() -> Value + Send + Sync>,
    env: vm2_slot::env::SlotEnv,
    registry: Arc<vm2_cluster::migration::Migrations>,
) -> Arc<dyn vm2_panel::handlers::cluster_manager::MigrationRunner> {
    let images = plane.images.clone();
    let records = plane.vm_store.clone();
    let routing_b = routing.clone();
    let Some(node) = plane.runtime.node.get().cloned() else {
        return Arc::new(crate::cp_wire::panel::UnwiredMigrations {
            vm_store: plane.vm_store.clone(),
        });
    };
    let proxies = plane.proxies.clone();
    let boot = Arc::new(vm2_cluster::node_runtime::LifecycleBootPort {
        lifecycle: plane.lifecycle.clone(),
        runtime: node,
        expected_image: Arc::new(move |vm| {
            let kernel = vm
                .get("kernel")
                .map(JsValue::to_js_string)
                .unwrap_or_default();
            images
                .spec(&kernel, "kvm")
                .map(|s| s.reference)
                .unwrap_or_default()
        }),
        reserved_on: Arc::new(move |node_id: &str, except: &str| {
            let routing = routing_b();
            let policy =
                vm2_cluster::placement::normalize_auto_placement(routing.get("auto_placement"));
            vm2_slot::vm_file::scan_vm_records(&records.vms_dir())
                .0
                .into_iter()
                .map(|(_, o)| to_serde(&JsValue::Object(o)))
                .filter(|v| {
                    v["node_id"].as_str() == Some(node_id) && v["id"].as_str() != Some(except)
                })
                .map(|v| {
                    vm2_cluster::placement::booked_mib(&v, &routing, &policy, &env)
                        * 1024.0
                        * 1024.0
                })
                .sum()
        }),
        allow_tcg: plane.allow_tcg,
        ipv6_enabled: Arc::new(move || {
            crate::cp_wire::refresh_record::pool_ipv6_enabled(Some(&proxies))
        }),
        node_arches: vm2_cluster::preflight::AMD64,
    });
    let ops = Arc::new(vm2_cluster::node_migration::NodeMigrationOps {
        mgr: plane.cluster.clone(),
        boot,
        poll_scale: 1.0,
    });
    let lifecycle = plane.lifecycle.clone();
    Arc::new(vm2_panel::handlers::cluster_manager::VmStoreMigrations {
        store: plane.vm_store.clone(),
        registry,
        ops,
        routing,
        watchdog: Some(Arc::new(HoldsMigrationWatchdog(plane.holds.clone()))),
        scheduler: Some(Arc::new(EngineDrain(engine))),
        spawn: Arc::new(move |vm_id: String, run| {
            let l = lifecycle.clone();
            tokio::spawn(async move {
                let _ = l.exec.run(&vm_id, || run).await;
            });
        }),
        new_job_id: Arc::new(vm2_slot::lifecycle::power::uuid_v4),
    })
}

// ----------------------------------------------------------------------------- restore hook

/// `backupService.onRestored`: reloads proxy pool, settings-backed host stores, kernel routing,
/// PG `vms` mirror (pending deletes stay deleted), `vm2-store` + `GatewayStore` L1/Redis caches,
/// `RoutingRuntime`, `RestoreHot` (logging/retention/gate rebuild), and triggers scheduler
/// topology resync.
pub struct FullReload {
    pub store: vm2_store::Store,
    pub gateway_store: Arc<gateway_store::GatewayStore>,
    pub plane: Arc<SlotPlane>,
    pub host: Arc<HostPlane>,
    pub routing: Arc<RoutingRuntime>,
    pub on_resync: ResyncCallback,
    pub reloads: Arc<AtomicU64>,
    pub hot: Option<Arc<crate::cp_wire::hot::RestoreHot>>,
}

#[async_trait::async_trait]
impl vm2_panel::backup::RestoreHook for FullReload {
    async fn restored(&self) -> Result<(), String> {
        match vm2_panel::handlers::proxies::PgProxyPersistence::load(&self.store).await {
            Ok((rows, cfg)) => {
                let now = vm2_jscompat::time::now_millis() as i64;
                let mut ctl = self.plane.proxies.ctl.lock().await;
                ctl.reload_rows(&rows, cfg.as_ref(), now);
            }
            Err(e) => tracing::warn!(error = %e, "[backup-restore] proxy pool reload failed"),
        }
        self.host.reload_stores().await;
        if let Some(hot) = &self.hot {
            hot.restored().await;
        } else if let Ok(doc) = vm2_core::routing::load_routing_config(&self.routing.path) {
            self.routing.replace_for_test(doc.clone());
            *self.host.kernel_routing.cur.write() = doc;
        } else {
            *self.host.kernel_routing.cur.write() = (self.host.routing)();
        }
        if let Err(e) = self
            .plane
            .mirror
            .reconcile_startup(&self.plane.vm_store)
            .await
        {
            tracing::warn!(error = %e, "[backup-restore] slot mirror reconcile failed");
        }
        self.store.cache().clear_all_local("backup_restore");
        // The cache domains of the restored tables (real key prefixes, not table names).
        let prefixes = vm2_store::cache::topology_prefixes(&[
            "api_keys",
            "api_key_pool_bindings",
            "settings",
            "proxies",
            "vms",
            "vm_pools",
            "scheduler_pools",
            "scheduler_pool_members",
            "users",
            "groups",
            "accounts",
            "refusal_session_blocks",
            "refusal_device_blocks",
            "refusal_guards",
        ]);
        let _ = self
            .gateway_store
            .cache
            .invalidate_prefixes_async(&prefixes, Some("backup_restore"))
            .await;
        self.gateway_store
            .cache
            .publish_invalidation(&prefixes, Some(&self.gateway_store.db))
            .await;
        (self.on_resync)("backup_restore");
        self.reloads.fetch_add(1, Ordering::AcqRel);
        tracing::info!("[backup-restore] full reload done");
        Ok(())
    }
}
