//! The production [`vm2_panel::p8::wiring::KernelInstaller`]: the P8 kernel routes' slot side,
//! assembled from this crate's pieces.
//!
//! | route | here |
//! |---|---|
//! | `POST /kernels/pull` | [`crate::release::PullEnv::pull`] |
//! | `POST /kernels/install`, `/kernels/crag-update` | [`crate::install::Installer`] (per slot on vm2-slot's queue, journal `kernel_operation`) |
//! | `GET /kernels/install`, `POST …/install/cancel` | [`crate::install::InstallRegistry`] |
//! | `GET /wrap-cli`, `POST /wrap-cli/make`, `/wrap-cli/kernel`, `/wrap-cli/crag-kernel`, `POST /vms/:id/wrap-cli/promote` | [`crate::wrap::WrapFiles`] |
//! | `POST /wrap-cli/kernel/release` | `downloadReleaseKernel` ([`crate::release::ReleaseSource`]) → replace binaries → kernel sync |
//! | `POST /wrap-cli/sync` | vm2-slot `SlotLifecycle::sync_installed_kernels` over `FleetOps` |
//! | `POST /dataplane` | [`crate::dataplane::DataplaneSwitch`] |
//! | `POST /vms/:id/wrap-cli/repair` | the route body (panel-routes.mjs:8543-8596) on the slot's queue |
//!
//! vm2d provides the execution seams ([`KernelExecution`]): the per-slot execution layer the
//! installer, switch and fleet drive, and the official-CC executor.

use crate::dataplane::{DataplaneOps, DataplaneSwitch, RoutingStore, Targets};
use crate::install::{InstallOps, InstallRegistry, InstallReq, Installer};
use crate::release::{PullEnv, ReleaseSource};
use crate::wrap::{CC_NODE_BIN, WRAP_CLI_BIN, WrapFiles};
use serde_json::{Value, json};
use std::sync::Arc;
use vm2_panel::handlers::kernels::DataplaneTargets;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::lifecycle::SlotLifecycle;
use vm2_slot::lifecycle::kernel_switch::{KernelSwitchRuntime, SwitchCtx};

/// What vm2d plugs in (all slot-side execution).
pub trait KernelExecution: Send + Sync {
    /// The installer's execution layer for one install call; `bind` = the caller may bind a
    /// host subscription (`cragSubscription` passed).
    fn install_ops(&self, bind: bool) -> Arc<dyn InstallOps>;
    /// The kernel-switch runtime (`kernelPolicyOps` + subscription release).
    fn switch_runtime(&self) -> Arc<dyn KernelSwitchRuntime>;
    /// The fleet layer of `syncInstalledKernels` (reload, telemetry, layout, kernel restart).
    fn fleet(&self) -> Arc<dyn vm2_slot::fleet::FleetOps>;
    /// The official-CC execution layer.
    fn official_cc(&self) -> Arc<dyn vm2_slot::official_cc::OfficialCcExec>;
    /// The dataplane batch's extra ops (projection, seed, license check, kernel sync).
    fn dataplane_ops(&self) -> Arc<dyn DataplaneOps>;
    /// `getCragLicense(..., { initialize: false }).license` and `(..., { preferInstalled: false })`.
    fn licenses(&self, vm: &Value) -> (Value, Value);
    /// `slotHost(vm).supports(cap)`: local slots everything, node slots `codex` only.
    fn host_supports(&self, vm: &Value, cap: &str) -> bool {
        let _ = cap;
        !vm.get("node_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    }
    /// The wrap-cli repair of a local slot (`materializeResolvedKernel` + `writeKernelConfig` +
    /// `restartRustKernel`) → `(wrap, kernel)` objects; `Err((code, message))` when the layout fails.
    fn wrap_repair_keep<'a>(
        &'a self,
        vm: &'a Value,
    ) -> vm2_crag::subscription::BoxFut<'a, Result<(Value, Value), (Value, Value)>>;
    /// `refreshClusterSlotPayloads(projectRoot, [vm], { routing })` for a node slot → item.
    fn refresh_cluster_slot<'a>(
        &'a self,
        vm: &'a Value,
    ) -> vm2_crag::subscription::BoxFut<'a, Value>;
}

pub struct SlotKernelInstaller {
    pub lifecycle: Arc<SlotLifecycle>,
    pub installer: Arc<Installer>,
    pub registry: Arc<InstallRegistry>,
    pub pull: Arc<PullEnv>,
    pub release: ReleaseSource,
    pub wrap: WrapFiles,
    pub dataplane: Arc<DataplaneSwitch>,
    pub routing: Arc<dyn RoutingStore>,
    pub exec: Arc<dyn KernelExecution>,
    /// `routing.official_cc` (the official CC bootstrap config).
    pub official_cc_config: Arc<dyn Fn() -> Value + Send + Sync>,
}

fn to_js_obj(v: &Value) -> JsObject {
    match from_serde(v) {
        JsValue::Object(o) => o,
        _ => JsObject::new(),
    }
}

impl SlotKernelInstaller {
    fn switch_ctx_for(&self, bind: bool) -> SwitchCtx {
        let routing = from_serde(&self.routing.get());
        SwitchCtx {
            runtime: self.exec.switch_runtime(),
            previous_routing: routing.clone(),
            routing,
            bind_subscription: bind,
            release_binding: None,
            maintenance: false,
            crag_license_projected: false,
        }
    }

    /// `runKernelSync` over the local slots (`syncInstalledKernels`).
    async fn kernel_sync(&self, body: &Value) -> Value {
        let ops = self.exec.fleet();
        let report = self
            .lifecycle
            .sync_installed_kernels(
                ops.as_ref(),
                &to_js_obj(body),
                &from_serde(&self.routing.get()),
            )
            .await;
        to_serde(&JsValue::Object(report))
    }
}

#[async_trait::async_trait]
impl vm2_panel::p8::wiring::KernelInstaller for SlotKernelInstaller {
    async fn pull(&self, kernel: &str, tag: &str, latest: bool) -> Value {
        self.pull.pull(&self.release, kernel, tag, latest).await
    }

    async fn install(&self, targets: Vec<Value>, preserve_selection: bool, bind: bool) -> Value {
        self.installer
            .install(
                self.exec.install_ops(bind),
                InstallReq {
                    targets: Value::Array(targets),
                    preserve_selection,
                    resume_id: None,
                },
            )
            .await
    }

    fn active_installs(&self) -> Vec<Value> {
        self.registry.list()
    }

    fn cancel_install(&self, id: &str, batch: bool) -> Value {
        self.registry
            .cancel(id, batch, self.exec.install_ops(false).as_ref())
    }

    fn cancel_all_installs(&self, allow: &(dyn Fn(&str) -> bool + Sync)) -> Vec<Value> {
        self.registry
            .cancel_all(allow, self.exec.install_ops(false).as_ref())
    }

    fn wrap_sample(&self) -> Value {
        self.wrap.describe()
    }

    fn default_dataplane(&self) -> String {
        let r = from_serde(&self.routing.get());
        vm2_slot::engine::resolve_kernel_dataplane(&JsValue::Object(JsObject::new()), &r)
            .filter(|d| !d.is_empty())
            .unwrap_or("wrap")
            .to_string()
    }

    fn replace_crag_kernel(&self, raw: &[u8]) -> Value {
        self.wrap.replace_crag_kernel(raw)
    }

    fn make_wrap_sample(&self, glibc_vm: &str) -> Value {
        self.wrap.make(glibc_vm)
    }

    fn replace_kernel(&self, raw: &[u8]) -> Value {
        self.wrap.replace_kernel(raw, "", "")
    }

    /// `POST /wrap-cli/kernel/release` (panel-routes.mjs:5943-6020).
    async fn kernel_release(&self, body: &Value) -> (u16, Value) {
        let tag = body.get("tag").and_then(Value::as_str).unwrap_or("");
        let (dl, bytes) = self
            .release
            .download_release_kernel(tag, &self.pull.project_root)
            .await;
        let Some(b) = bytes else {
            let code = dl.get("code").and_then(Value::as_str).unwrap_or("");
            return (
                vm2_crag::release_kernel::kernel_release_http_status(code),
                json!({ "ok": false, "error": { "code": dl.get("code"), "message": dl.get("error") } }),
            );
        };
        let fail = |r: Value| {
            (
                400,
                json!({ "ok": false, "error": { "code": r.get("code"), "message": r.get("error") } }),
            )
        };
        let replaced = self.wrap.replace_kernel(&b.kernel, "github", &b.tag);
        if replaced.get("ok") != Some(&Value::Bool(true)) {
            return fail(replaced);
        }
        let cli = self.wrap.replace_cli(&b.cli_node, WRAP_CLI_BIN);
        if cli.get("ok") != Some(&Value::Bool(true)) {
            return fail(cli);
        }
        let mut cc = Value::Null;
        if let Some(bytes) = &b.cc_node {
            cc = self.wrap.replace_cli(bytes, CC_NODE_BIN);
            if cc.get("ok") != Some(&Value::Bool(true)) {
                return fail(cc);
            }
        }
        let mut crag = Value::Null;
        if let Some(bytes) = &b.crag {
            crag = self.wrap.replace_crag_kernel(bytes);
            if crag.get("ok") != Some(&Value::Bool(true)) {
                return fail(crag);
            }
        }
        let report = self.kernel_sync(body).await;
        let release = json!({
            "tag": dl.get("tag"),
            "version": dl.get("version"),
            "asset": dl.get("asset"),
            "size": dl.get("size"),
            "cli_node": dl.get("cliNode").and_then(|c| c.get("asset")),
            "cli_node_size": cli.get("size"),
            "cc_node": dl.get("ccNode").and_then(|c| c.get("asset")).cloned().unwrap_or(Value::Null),
            "cc_node_size": cc.get("size").cloned().unwrap_or(json!(0)),
            "crag": dl.get("crag").and_then(|c| c.get("asset")).cloned().unwrap_or(Value::Null),
            "crag_size": crag.get("size").cloned().unwrap_or(json!(0)),
            "crag_skipped": b.crag.is_none(),
        });
        if report.get("ok") != Some(&Value::Bool(true)) {
            return (
                400,
                json!({
                    "ok": false,
                    "error": {
                        "code": "kernel_sync_failed",
                        "message": format!(
                            "已写入 {}，槽同步 {}/{} 失败",
                            b.tag,
                            report.get("ok_count").cloned().unwrap_or(json!(0)),
                            report.get("total").cloned().unwrap_or(json!(0))
                        ),
                    },
                    "data": { "release": release, "kernel": replaced, "sync": report },
                }),
            );
        }
        (
            200,
            json!({ "ok": true, "data": { "release": release, "kernel": replaced, "sync": report } }),
        )
    }

    async fn sync(&self, body: &Value) -> Value {
        self.kernel_sync(body).await
    }

    async fn dataplane(&self, value: &str, targets: DataplaneTargets, bind: bool) -> (u16, Value) {
        let t = match targets {
            DataplaneTargets::All => Targets::All,
            DataplaneTargets::Ids(v) => Targets::Ids(v),
        };
        let restart = true;
        let make = |b: bool| self.switch_ctx_for(b);
        self.dataplane.run(value, t, restart, bind, &make).await
    }

    fn host_supports(&self, vm: &Value, cap: &str) -> bool {
        self.exec.host_supports(vm, cap)
    }

    fn capture_wrap_sample(&self, vm: &Value) -> Value {
        self.wrap.capture(vm)
    }

    /// `POST /vms/:id/wrap-cli/repair` (panel-routes.mjs:8543-8596) under the slot's queue.
    /// `mode: traits` is the reset command's job (vm2-slot `SlotCmd::Reset { Traits }`), not a
    /// second teardown path here (S6c-2).
    async fn wrap_repair(&self, id: &str, mode: &str) -> (u16, Value) {
        let lc = self.lifecycle.clone();
        let exec = self.exec.clone();
        let mode = mode.to_string();
        let vm_id = id.to_string();
        let r = self
            .lifecycle
            .exec
            .run(id, move || async move {
                let Some(vm) = lc.read_record(&vm_id).map(|r| to_serde(&JsValue::Object(r))) else {
                    return (404, json!({ "ok": false, "error": { "message": "vm not found" } }));
                };
                if vm2_slot::kind::is_codex_vm(&from_serde(&vm)) {
                    return (
                        409,
                        json!({ "ok": false, "error": { "code": "codex_kernel_only", "message": "Codex 槽只使用控制面 Codex kernel" } }),
                    );
                }
                let node = vm
                    .get("node_id")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty());
                if node {
                    let item = exec.refresh_cluster_slot(&vm).await;
                    if item.get("ok") != Some(&Value::Bool(true)) {
                        return (
                            400,
                            json!({ "ok": false, "error": { "code": item.get("code").cloned().unwrap_or(json!("slot_payload_refresh_failed")), "message": item.get("error").cloned().unwrap_or(json!("集群槽换镜像失败")) } }),
                        );
                    }
                    return (
                        200,
                        json!({ "ok": true, "data": { "mode": mode, "wrap": { "ok": true, "baked": true, "image": item.get("image") }, "kernel": item.get("kernel") } }),
                    );
                }
                if mode == "traits" {
                    let r = lc
                        .run(
                            &vm_id,
                            vm2_slot::lifecycle::SlotCmd::Reset {
                                mode: vm2_slot::lifecycle::ResetMode::Traits,
                                actor: "wrap-repair".into(),
                            },
                        )
                        .await;
                    return match r {
                        Ok(d) => (
                            200,
                            json!({ "ok": true, "data": { "mode": "traits", "rebuild": "traits", "boot": to_serde(&JsValue::Object(d.extra)) } }),
                        ),
                        Err(e) => (
                            if e.status >= 400 { e.status } else { 500 },
                            json!({ "ok": false, "error": { "code": e.code, "message": e.message } }),
                        ),
                    };
                }
                match exec.wrap_repair_keep(&vm).await {
                    Ok((wrap, kernel)) => (
                        200,
                        json!({ "ok": true, "data": { "mode": mode, "wrap": wrap, "kernel": kernel } }),
                    ),
                    Err((code, message)) => (
                        400,
                        json!({ "ok": false, "error": { "code": code, "message": message } }),
                    ),
                }
            })
            .await;
        r.unwrap_or_else(|e| {
            (
                409,
                json!({ "ok": false, "error": { "code": "migration_busy", "message": e.to_string() } }),
            )
        })
    }

    fn switch_ctx(&self, bind: bool) -> SwitchCtx {
        self.switch_ctx_for(bind)
    }

    fn official_cc(&self) -> (Arc<dyn vm2_slot::official_cc::OfficialCcExec>, Value) {
        (self.exec.official_cc(), (self.official_cc_config)())
    }

    fn licenses(&self, vm: &Value) -> (Value, Value) {
        self.exec.licenses(vm)
    }
}

/// `persistRoutingPatch(patch)` of vm2d's routing.json store.
pub type PersistRouting = Arc<dyn Fn(&Value) -> Result<(), String> + Send + Sync>;

/// [`RoutingStore`] over a shared routing value and a persist callback (vm2d's routing.json store).
pub struct SharedRouting {
    pub cur: parking_lot::RwLock<Value>,
    pub persist: PersistRouting,
}

impl RoutingStore for SharedRouting {
    fn get(&self) -> Value {
        self.cur.read().clone()
    }
    fn persist_inference(&self, inference: Value) -> Result<(), String> {
        let mut next = self.cur.read().clone();
        if !next.is_object() {
            next = json!({});
        }
        next["inference"] = inference;
        (self.persist)(&json!({ "inference": next["inference"].clone() }))?;
        *self.cur.write() = next;
        Ok(())
    }
    fn restore(&self, previous: Value) {
        *self.cur.write() = previous;
    }
}
