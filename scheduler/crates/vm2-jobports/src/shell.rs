//! In-slot exec for the cli-node guard and the CRAG zombie scan (vm2-slotjobs [`SlotShell`]):
//! `host.dockerApi()` + `execDetached` / `execCapture` on `slotContainerName({ vm })`
//! (vm/cli-node-guard.mjs:96-125, vm/crag-zombie-guard.mjs:138-151).
//!
//! The command and user come from the guard (`slotExecCmd`, byte-identical scripts, golden in
//! vm2-slotjobs); this only runs them on the right daemon (I2's [`DockerHosts`]: local, or the node's
//! daemon over SSH). `host.native` = a macOS cluster node (no `/proc`, no Docker): the guards skip it.
//! A node Docker slot bakes its kernel into the image (`host.bakedKernel`): the guard re-asserts the
//! onboarding flags with S10b's `NODE_CLAUDE_SETUP_PY` command (vm2-cluster `node_setup`).

use std::sync::Arc;
use std::time::Duration;

use vm2_cluster::manager::ClusterManager;
use vm2_hostports::host::DockerHosts;
use vm2_slot::docker_engine::ExecSpec;
use vm2_slot::env::SlotEnv;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::to_serde;
use vm2_slot::slot_exec::slot_exec_container;
use vm2_slotjobs::guards::SlotShell;
use vm2_slotjobs::world::BoxFut;

/// `scanSlotZombies` reads at most 4096 bytes (`maxOutputBytes: 4096`).
pub const ZOMBIE_SCAN_MAX_OUTPUT: usize = 4096;

pub struct HostSlotShell {
    pub hosts: Arc<dyn DockerHosts>,
    /// `nodePlatform(id)` (`'darwin'` = a macOS native node); see [`HostSlotShell::cluster_platform`].
    pub node_platform: Arc<dyn Fn(&str) -> String + Send + Sync>,
    pub env: SlotEnv,
    /// `slotShell.liveShellTokens()` (P2 panel terminals).
    pub live_tokens: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
}

impl HostSlotShell {
    /// `nodePlatform` from the cluster's cached host facts (`linux` when unknown, like Node).
    pub fn cluster_platform(
        cluster: Arc<ClusterManager>,
    ) -> Arc<dyn Fn(&str) -> String + Send + Sync> {
        Arc::new(move |id: &str| cluster.cached_platform(id))
    }
}

fn node_of(vm: &JsObject) -> Option<String> {
    vm.get("node_id")
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string)
}

impl SlotShell for HostSlotShell {
    fn exec_detached<'a>(
        &'a self,
        vm: &'a JsObject,
        cmd: Vec<String>,
        user: String,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let jv = JsValue::Object(vm.clone());
            let d = self.hosts.docker_for(&to_serde(&jv)).await?;
            let spec = ExecSpec {
                cmd,
                user,
                ..ExecSpec::default()
            };
            d.exec_detached(&slot_exec_container(&jv), &spec)
                .await
                .map_err(|e| e.message)
        })
    }

    fn exec_capture<'a>(
        &'a self,
        vm: &'a JsObject,
        cmd: Vec<String>,
        user: String,
        timeout_ms: u64,
    ) -> BoxFut<'a, Result<(i64, String), String>> {
        Box::pin(async move {
            let jv = JsValue::Object(vm.clone());
            let d = self.hosts.docker_for(&to_serde(&jv)).await?;
            let spec = ExecSpec {
                cmd,
                user,
                ..ExecSpec::default()
            };
            d.exec_capture(
                &slot_exec_container(&jv),
                &spec,
                Duration::from_millis(timeout_ms),
                ZOMBIE_SCAN_MAX_OUTPUT,
            )
            .await
            .map(|r| (r.exit_code, r.stdout_text()))
            .map_err(|e| e.message)
        })
    }

    fn native_host(&self, vm: &JsObject) -> bool {
        node_of(vm).is_some_and(|node| (self.node_platform)(&node) == "darwin")
    }

    fn baked_kernel_setup(&self, vm: &JsObject) -> Option<(Vec<String>, String)> {
        vm2_cluster::node_setup::guard_setup_cmd(&JsValue::Object(vm.clone()), &self.env)
    }

    fn live_tokens(&self) -> Vec<String> {
        (self.live_tokens)()
    }
}
