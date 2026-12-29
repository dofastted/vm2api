//! The execution layer of node slots for vm2-slot's lifecycle (`slotHost(vm)` = `nodeHost`,
//! `vm/slot-host.mjs:376`): [`NodeSlotRuntime`] implements `vm2_slot::lifecycle::SlotRuntime`
//! for records with a `node_id` — start / reload through [`crate::node_boot`], stop / destroy
//! through [`crate::remote_slot`] (Engine-404-confirmed teardown) — and persists the node runtime
//! into the record the way `persistNodeRuntime` does.
//!
//! vm2d composes it with the local runtime: `node_id` set → this one, else the local driver.
//! The parts it does not own (CRAG admission, seeding a fresh home, license checks, timezone,
//! drain waits) are delegated to the `inner` runtime vm2d passes in.
#![allow(clippy::result_large_err)]

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::lifecycle::{
    Boot, BoxFut, Destroy, Diagnosis, Halt, Reloaded, SlotRuntime, StartOpts, StepError,
};
use vm2_slot::slot_agent::{
    AGENT_DEFAULT_TIMEOUT_MS, AgentConnOverrides, AgentReply, AgentRpc, CallOpts,
    CustomKvmPushOutcome, KvmSlotAgentClient, call_agent_rpc_on_stream, cleanup_outcome,
    is_slot_container_running, push_custom_kvm_slot_credentials_local,
    push_custom_kvm_slot_credentials_with_client,
};

use crate::js::to_js;
use crate::manager::ClusterManager;
use crate::node_boot::{
    BootResult, BootSession, BootState, ImageSource, NodeBootEnv, RelayPort, StartArgs,
    refresh_docker_slot_payload, reload_remote_slot, start_remote_slot,
};
use crate::remote_fs::{NameRng, OsRng};
use crate::remote_slot::{NodeSession, destroy_remote_slot, stop_remote_slot};
use crate::ssh::session::BoxFut as CBoxFut;

/// `clusterManager().ensureSlotRelays(nodeId, vmId)` as the boot's relay port.
pub struct ManagerRelays(pub Arc<ClusterManager>);

impl RelayPort for ManagerRelays {
    fn ensure<'a>(
        &'a self,
        node_id: &'a str,
        vm_id: &'a str,
    ) -> CBoxFut<'a, crate::ClusterResult<(String, String)>> {
        Box::pin(async move {
            let (k, w) = self.0.ensure_slot_relays(node_id, vm_id).await?;
            Ok((
                k.to_string_lossy().to_string(),
                w.to_string_lossy().to_string(),
            ))
        })
    }
}

/// `persistVmRuntime(projectRoot, vm.id, boot.runtime)` + the machine backfill.
pub trait RecordWriter: Send + Sync {
    fn persist_runtime(&self, vm_id: &str, runtime: &JsObject);
}

/// Node slots' `SlotRuntime`.
pub struct NodeSlotRuntime {
    pub mgr: Arc<ClusterManager>,
    pub env: Arc<dyn NodeBootEnv>,
    pub images: Arc<dyn ImageSource>,
    pub records: Arc<dyn RecordWriter>,
    /// What node slots share with local slots (seed, license, timezone, drain).
    pub inner: Arc<dyn SlotRuntime>,
    pub state: BootState,
    pub rng: Arc<dyn NameRng>,
}

impl NodeSlotRuntime {
    pub fn new(
        mgr: Arc<ClusterManager>,
        env: Arc<dyn NodeBootEnv>,
        images: Arc<dyn ImageSource>,
        records: Arc<dyn RecordWriter>,
        inner: Arc<dyn SlotRuntime>,
    ) -> Arc<Self> {
        Arc::new(Self {
            mgr,
            env,
            images,
            records,
            inner,
            state: BootState::default(),
            rng: Arc::new(OsRng),
        })
    }

    pub fn node_of(vm: &JsObject) -> Option<String> {
        crate::remote_slot::vm_node_id(vm)
    }

    async fn session(&self, vm: &JsObject) -> Result<NodeSession, BootResult> {
        let node = Self::node_of(vm).unwrap_or_default();
        NodeSession::open(&self.mgr, &node)
            .await
            .map_err(|e| BootResult {
                ok: false,
                action: String::new(),
                code: Some(e.code),
                error: Some(e.message),
                runtime: None,
            })
    }

    fn persist(&self, vm: &JsValue, r: &BootResult) {
        if !r.ok {
            return;
        }
        if let (Some(id), Some(JsValue::Object(rt))) =
            (vm.get("id").map(JsValue::to_js_string), vm.get("runtime"))
        {
            self.records.persist_runtime(&id, rt);
        }
    }

    /// `startRemoteSlot(vm, projectRoot, { recreate, pinnedImageId })` (the record is updated in
    /// place and the runtime persisted).
    pub async fn start(&self, vm: &JsObject, args: &StartArgs) -> BootResult {
        let ns = match self.session(vm).await {
            Ok(s) => s,
            Err(r) => return r,
        };
        let bs = BootSession {
            ns: &ns,
            rng: &*self.rng,
        };
        let relays = ManagerRelays(self.mgr.clone());
        let mut v = JsValue::Object(vm.clone());
        let r = start_remote_slot(
            &bs,
            &self.state,
            &*self.env,
            &*self.images,
            &relays,
            &mut v,
            args,
        )
        .await;
        self.persist(&v, &r);
        r
    }

    /// `refreshDockerSlotPayload(vm, projectRoot, { recreate })` (the runtime of a recreated
    /// container is persisted like a start's).
    pub async fn refresh_payload(&self, vm: &JsObject, recreate: bool) -> serde_json::Value {
        let ns = match self.session(vm).await {
            Ok(s) => s,
            Err(r) => {
                return serde_json::json!({ "id": vm.get("id").map(JsValue::to_js_string),
                    "node_id": Self::node_of(vm), "ok": false, "code": r.code, "error": r.error });
            }
        };
        let bs = BootSession {
            ns: &ns,
            rng: &*self.rng,
        };
        let relays = ManagerRelays(self.mgr.clone());
        let mut v = JsValue::Object(vm.clone());
        let out = refresh_docker_slot_payload(
            &bs,
            &self.state,
            &*self.env,
            &*self.images,
            &relays,
            &mut v,
            recreate,
        )
        .await;
        if out.get("restarted") == Some(&serde_json::Value::Bool(true)) {
            if let (Some(id), Some(JsValue::Object(rt))) =
                (v.get("id").map(JsValue::to_js_string), v.get("runtime"))
            {
                self.records.persist_runtime(&id, rt);
            }
        }
        out
    }

    /// The node host's `syncCredentials(vm, slotDir)` (slot-host.mjs:449, `pushSlotCredentials`):
    /// project the panel's credential (email stripped) to the node and keep the remote
    /// `.credentials.json` link onto it. `Err` = the node or the push failed.
    pub async fn sync_credentials(&self, vm: &JsObject) -> Result<bool, String> {
        let ns = self
            .session(vm)
            .await
            .map_err(|r| r.error.unwrap_or_default())?;
        let bs = BootSession {
            ns: &ns,
            rng: &*self.rng,
        };
        crate::node_boot::reconcile_slot_credentials(
            &bs,
            &self.state,
            &*self.env,
            &JsValue::Object(vm.clone()),
        )
        .await
        .map_err(|e| e.message)
    }

    /// Zero-restart push of the verified CRAG v2 auth CLI tree onto a running remote slot's
    /// `slot-bin` (`/opt/kin-live`) bind mount. The control-plane half is settled before the node
    /// is contacted, so its errors never read as SSH ones.
    pub async fn push_auth_crag_slot(
        &self,
        vm: &JsObject,
    ) -> crate::error::ClusterResult<crate::node_boot::AuthCragPush> {
        let v = JsValue::Object(vm.clone());
        let payload = match crate::node_boot::auth_crag_payload(&*self.env, &v)? {
            Ok(payload) => payload,
            Err(outcome) => return Ok(outcome),
        };
        let ns = NodeSession::open(&self.mgr, &Self::node_of(vm).unwrap_or_default()).await?;
        let bs = BootSession {
            ns: &ns,
            rng: &*self.rng,
        };
        crate::node_boot::push_auth_crag_slot(&bs, &self.state, &*self.env, &v, payload).await?;
        Ok(crate::node_boot::AuthCragPush::Pushed)
    }

    /// Push sanitized credentials to a **remote custom-erofs KVM** slot: first projects `0400`
    /// credentials onto the node over SFTP (`sync_credentials`), then forwards the NDJSON RPC
    /// over SSH `direct-streamlocal` into `<host.root>/vms/<id>/kvm/agent.sock` via
    /// [`KvmSlotAgentClient`] (`SshKvmSlotAgentRpc`). Returns `Skipped("slot_stopped")` when the
    /// remote container is stopped and fails closed when it is running.
    pub async fn sync_custom_kvm_credentials(
        &self,
        vm: &JsObject,
        slot_dir: &Path,
        timeout_ms: Option<u64>,
    ) -> Result<CustomKvmPushOutcome, String> {
        let pushed_node = self.sync_credentials(vm).await?;
        if !pushed_node {
            return Ok(CustomKvmPushOutcome::Skipped {
                reason: "local_missing",
            });
        }
        let node_id = Self::node_of(vm).ok_or_else(|| "node_id missing".to_string())?;
        let vm_id = vm
            .get("id")
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string)
            .unwrap_or_default();
        if vm_id.is_empty() {
            return Err("vm id missing".into());
        }
        let client = KvmSlotAgentClient::new(
            SshKvmSlotAgentRpc::new(self.mgr.clone(), node_id.clone(), vm_id),
            timeout_ms,
        );
        let mgr = self.mgr.clone();
        let vm_clone = vm.clone();
        push_custom_kvm_slot_credentials_with_client(
            vm,
            slot_dir,
            &client,
            timeout_ms,
            || async move {
                match mgr.docker(&node_id).await {
                    Ok(engine) => is_slot_container_running(&engine, &vm_clone).await,
                    Err(_) => {
                        vm_clone
                            .get("status")
                            .map(JsValue::to_js_string)
                            .unwrap_or_default()
                            .to_lowercase()
                            == "running"
                    }
                }
            },
        )
        .await
        .map_err(|e| format!("{}: {}", e.code, e.message))
    }

    /// Genuinely wipe remote node credential, Claude profile, and session/telemetry files for a
    /// slot (never a log-only stub). For custom-erofs KVM slots, also invokes
    /// `wipe_slot_credentials` on the guest `kin-slot-agent` over SSH `direct-streamlocal`
    /// (skipping cleanly when the guest agent is stopped/unreachable, failing closed on real
    /// agent errors).
    pub async fn wipe_credentials(
        &self,
        vm: &JsObject,
        is_custom_kvm: bool,
    ) -> Result<Vec<String>, String> {
        let node_id = Self::node_of(vm).ok_or_else(|| "node_id missing".to_string())?;
        let vm_id = vm
            .get("id")
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string)
            .unwrap_or_default();
        if vm_id.is_empty() {
            return Err("vm id missing".into());
        }
        let ns = self
            .session(vm)
            .await
            .map_err(|r| r.error.unwrap_or_default())?;
        let remote_dir = format!("{}/vms/{vm_id}", ns.host.root);
        let mut cleared = crate::node_files::wipe_slot_credentials(&*ns.conn.session, &remote_dir)
            .await
            .map_err(|e| e.message)?;
        if is_custom_kvm {
            let client = KvmSlotAgentClient::new(
                SshKvmSlotAgentRpc::new(self.mgr.clone(), node_id, vm_id),
                None,
            );
            let reply = client.wipe_slot_credentials(&CallOpts::default()).await;
            let mapped = cleanup_outcome(&reply, "kvm_wipe_credentials_failed");
            if mapped.get("ok") != Some(&JsValue::Bool(true)) {
                let code = mapped
                    .get("error")
                    .map(JsValue::to_js_string)
                    .unwrap_or_else(|| "kvm_wipe_credentials_failed".into());
                let msg = mapped
                    .get("message")
                    .map(JsValue::to_js_string)
                    .unwrap_or_default();
                return Err(if msg.is_empty() {
                    code
                } else {
                    format!("{code}: {msg}")
                });
            }
            if let Some(JsValue::Array(items)) = mapped.get("cleared") {
                for item in items {
                    let label = item.to_js_string();
                    if !label.is_empty() && !cleared.contains(&label) {
                        cleared.push(label);
                    }
                }
            }
        }
        Ok(cleared)
    }

    /// `reloadRemoteSlot(vm, projectRoot)`.
    pub async fn reload_node(&self, vm: &JsObject) -> BootResult {
        let ns = match self.session(vm).await {
            Ok(s) => s,
            Err(r) => return r,
        };
        let bs = BootSession {
            ns: &ns,
            rng: &*self.rng,
        };
        let relays = ManagerRelays(self.mgr.clone());
        let mut v = JsValue::Object(vm.clone());
        let r =
            reload_remote_slot(&bs, &self.state, &*self.env, &*self.images, &relays, &mut v).await;
        self.persist(&v, &r);
        r
    }
}

fn runtime_of(r: &BootResult) -> Option<JsObject> {
    r.runtime
        .as_ref()
        .and_then(|v| to_js(v).as_object().cloned())
}

impl SlotRuntime for NodeSlotRuntime {
    fn start_ready<'a>(&'a self, vm: &'a JsObject, opts: StartOpts) -> BoxFut<'a, Boot> {
        Box::pin(async move {
            if Self::node_of(vm).is_none() {
                return self.inner.start_ready(vm, opts).await;
            }
            let r = self
                .start(
                    vm,
                    &StartArgs {
                        recreate: opts.recreate,
                        pinned_image_id: opts.pinned_image_id.clone(),
                    },
                )
                .await;
            Boot {
                ok: r.ok,
                status: (!r.ok).then_some(500),
                code: r.code.clone(),
                error: r.error.clone(),
                runtime: runtime_of(&r),
                ..Boot::default()
            }
        })
    }

    fn stop<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Halt> {
        Box::pin(async move {
            if Self::node_of(vm).is_none() {
                return self.inner.stop(vm).await;
            }
            let r = stop_remote_slot(&self.mgr, vm).await;
            Halt {
                ok: r["ok"] == serde_json::json!(true),
                error: r["error"].as_str().map(str::to_string),
                action: r["action"].as_str().unwrap_or("").to_string(),
                runtime: None,
                // P6's panel view of the stopped record is a host-slot detail; node slots answer
                // without it (the panel falls back to the registry record).
                public_view: None,
            }
        })
    }

    fn reload<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Reloaded> {
        Box::pin(async move {
            if Self::node_of(vm).is_none() {
                return self.inner.reload(vm).await;
            }
            let r = self.reload_node(vm).await;
            Reloaded {
                ok: r.ok,
                code: r.code.clone(),
                error: r.error.clone(),
                action: r.action.clone(),
                runtime: runtime_of(&r),
            }
        })
    }

    fn destroy<'a>(&'a self, vm: &'a JsObject, reclaim_seat: bool) -> BoxFut<'a, Destroy> {
        Box::pin(async move {
            if Self::node_of(vm).is_none() {
                return self.inner.destroy(vm, reclaim_seat).await;
            }
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            if !id.is_empty() {
                // N2: Always invalidate cached prepared-dir entries on teardown so a reset/reboot
                // on the same SSH connection cannot skip recreating the directory & generation marker.
                self.state.prepared.forget_vm(&id);
            }
            let r = destroy_remote_slot(&self.mgr, vm).await;
            let ok = r["teardownConfirmed"] == serde_json::json!(true);
            Destroy {
                ok,
                http_status: (!ok).then_some(502),
                code: r["code"].as_str().map(str::to_string),
                error: r["error"].as_str().map(str::to_string),
                action: r["action"].as_str().unwrap_or("").to_string(),
                reclaim_pending: false,
            }
        })
    }

    fn release_stopped_seat<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, ()> {
        self.inner.release_stopped_seat(vm)
    }

    fn diagnose<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Diagnosis> {
        Box::pin(async move {
            if Self::node_of(vm).is_none() {
                return self.inner.diagnose(vm).await;
            }
            // The container half of `diagnoseSlotServices` for a node slot; kernel health
            // through the relay is the inner runtime's (same socket path as a local slot).
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            let running = match self.session(vm).await {
                Ok(ns) => matches!(
                    crate::remote_slot::inspect(&ns, &vm2_slot::naming::container_name(&id)).await,
                    Ok(Some(i)) if i.pointer("/State/Running") == Some(&serde_json::Value::Bool(true))
                ),
                Err(_) => false,
            };
            let status = if running { "ok" } else { "error" };
            Diagnosis {
                ok: running,
                checks: vec![(
                    "container".into(),
                    status.into(),
                    (!running).then(|| "container_not_running".into()),
                )],
                raw: to_js(&serde_json::json!({"ok": running})),
            }
        })
    }

    fn seed_fresh_home<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
        self.inner.seed_fresh_home(vm)
    }

    fn seed_fresh_home_with<'a>(
        &'a self,
        vm: &'a JsObject,
        preinstall_both: bool,
    ) -> BoxFut<'a, Result<(), StepError>> {
        self.inner.seed_fresh_home_with(vm, preinstall_both)
    }

    fn check_crag_license(&self, vm: &JsObject) -> Result<(), StepError> {
        self.inner.check_crag_license(vm)
    }

    fn fill_timezone<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, ()> {
        self.inner.fill_timezone(vm_id)
    }

    fn wait_drained<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
        self.inner.wait_drained(vm)
    }

    fn validate_machine(&self, vm: &JsObject) -> Result<(), StepError> {
        self.inner.validate_machine(vm)
    }
}

/// `(node_id, except_vm) → bytes` booked on a node.
pub type ReservedOn = Arc<dyn Fn(&str, &str) -> f64 + Send + Sync>;

/// `BootPort` of the cold migration over vm2-slot's lifecycle (`powerOnSlot({ by: 'migration',
/// runtimeOptions: { pinnedImageId } })` + `diagnoseSlotServices`).
pub struct LifecycleBootPort {
    pub lifecycle: Arc<vm2_slot::lifecycle::SlotLifecycle>,
    pub runtime: Arc<NodeSlotRuntime>,
    /// `slotImageSpec(projectRoot, kernel, { runtime: 'kvm' }).ref`.
    pub expected_image: Arc<dyn Fn(&JsObject) -> String + Send + Sync>,
    /// Other slots booked on a node, bytes (`listVms` filtered, KVM overhead included).
    pub reserved_on: ReservedOn,
    pub allow_tcg: bool,
    /// `proxy_pool_config.ipv6_enabled`, read when a migration checks its exit.
    pub ipv6_enabled: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Node architectures slot images exist for: production = amd64 only
    /// (`preflight::AMD64`); the arm64 throwaway test nodes pass their own (S10-06).
    pub node_arches: &'static [&'static str],
}

impl crate::node_migration::BootPort for LifecycleBootPort {
    fn power_on<'a>(
        &'a self,
        vm_id: &'a str,
        pinned_image: Option<&'a str>,
        bind_subscription: bool,
    ) -> BoxFut<'a, crate::migration::BootOutcome> {
        Box::pin(async move {
            match self
                .lifecycle
                .power_on_with(
                    vm_id,
                    vm2_slot::lifecycle::StartBy::Migration,
                    bind_subscription,
                    pinned_image.map(str::to_string),
                )
                .await
            {
                Ok(p) => crate::migration::BootOutcome {
                    ok: p.boot.ok,
                    kernel_not_ready: p.boot.kernel_ok == Some(false),
                    ..Default::default()
                },
                Err(e) => crate::migration::BootOutcome {
                    ok: false,
                    code: Some("start_failed".into()),
                    cause_code: Some(e.code),
                    ..Default::default()
                },
            }
        })
    }
    fn diagnose<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, bool> {
        Box::pin(async move {
            let Ok(Some(vm)) = self.lifecycle.deps.store.read(vm_id) else {
                return false;
            };
            self.runtime.diagnose(&vm).await.ok
        })
    }
    fn reserved_on(&self, node_id: &str, except_vm: &str) -> f64 {
        (self.reserved_on)(node_id, except_vm)
    }
    fn expected_image(&self, vm: &JsObject) -> String {
        (self.expected_image)(vm)
    }
    fn ipv6_enabled(&self) -> bool {
        (self.ipv6_enabled)()
    }
    fn allow_tcg(&self) -> bool {
        self.allow_tcg
    }
    fn node_arches(&self) -> &'static [&'static str] {
        self.node_arches
    }
}

// ---------------------------------------------------------------------------
// SSH direct-streamlocal KVM Slot Agent RPC + RFPUB ClusterRefreshPublisher

/// [`AgentRpc`] transport that forwards `kin-slot-agent` NDJSON RPC calls directly to a remote
/// node's `<host.root>/vms/<vm_id>/kvm/agent.sock` over SSH `direct-streamlocal`, authenticated
/// by `<host.root>/vms/<vm_id>/kvm/.agent-token`.
#[derive(Clone)]
pub struct SshKvmSlotAgentRpc {
    pub mgr: Arc<ClusterManager>,
    pub node_id: String,
    pub vm_id: String,
}

impl SshKvmSlotAgentRpc {
    pub fn new(
        mgr: Arc<ClusterManager>,
        node_id: impl Into<String>,
        vm_id: impl Into<String>,
    ) -> Self {
        Self {
            mgr,
            node_id: node_id.into(),
            vm_id: vm_id.into(),
        }
    }

    fn fail_reply(id: &str, code: &str, message: impl Into<String>) -> AgentReply {
        AgentReply(
            JsObject::new()
                .with("ok", false)
                .with("id", id)
                .with("error", code)
                .with("message", message.into()),
        )
    }
}

impl AgentRpc for SshKvmSlotAgentRpc {
    async fn call(&self, op: &str, params: &JsObject, id: &str, timeout_ms: u64) -> AgentReply {
        let total_ms = if timeout_ms == 0 {
            AGENT_DEFAULT_TIMEOUT_MS
        } else {
            timeout_ms.max(10)
        };
        let deadline = Instant::now() + Duration::from_millis(total_ms);
        let remaining = || deadline.saturating_duration_since(Instant::now());

        let token = match tokio::time::timeout(
            remaining(),
            self.mgr.read_slot_agent_token(&self.node_id, &self.vm_id),
        )
        .await
        {
            Ok(Ok(t)) => t,
            Ok(Err(e)) => {
                let code = if e.code == "agent_token_missing" {
                    "agent_unreachable"
                } else {
                    e.code.as_str()
                };
                return Self::fail_reply(id, code, e.message);
            }
            Err(_) => {
                return Self::fail_reply(
                    id,
                    "agent_timeout",
                    format!("remote kin-slot-agent token read timed out after {total_ms}ms"),
                );
            }
        };

        let connect_wait = remaining();
        if connect_wait.is_zero() {
            return Self::fail_reply(
                id,
                "agent_timeout",
                format!("remote kin-slot-agent RPC '{op}' timed out after {total_ms}ms"),
            );
        }
        let stream = match tokio::time::timeout(
            connect_wait,
            self.mgr
                .connect_slot_agent_socket(&self.node_id, &self.vm_id, connect_wait),
        )
        .await
        {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                // Missing socket / ECONNREFUSED on a stopped remote container surface as
                // `streamlocal_failed` / `unix_bridge_failed` -> map to `agent_unreachable` so
                // stopped slots skip cleanly while running slots fail closed.
                let code = if matches!(
                    e.code.as_str(),
                    "streamlocal_failed" | "unix_bridge_failed" | "node_not_ready"
                ) {
                    "agent_unreachable"
                } else {
                    e.code.as_str()
                };
                return Self::fail_reply(id, code, e.message);
            }
            Err(_) => {
                return Self::fail_reply(
                    id,
                    "agent_timeout",
                    format!("remote kin-slot-agent connect timed out after {total_ms}ms"),
                );
            }
        };

        let rpc_ms = remaining().as_millis().clamp(10, u64::MAX as u128) as u64;
        call_agent_rpc_on_stream(stream, &token, op, params, id, rpc_ms).await
    }
}

/// Slot-record lookup seam for [`ClusterRefreshPublisher`].
pub trait SlotRecordLookup: Send + Sync {
    fn read_vm(&self, vm_id: &str) -> Option<JsObject>;
}

/// Optional best-effort post-push kernel credentials-sync notification (`POST /internal/credentials-sync`).
#[async_trait::async_trait]
pub trait KernelCredentialsNotifier: Send + Sync {
    async fn notify_credentials_sync(&self, vm: &JsObject, slot_dir: &Path);
}

/// No-op kernel notifier (default when caller handles notifications separately).
pub struct NoKernelNotifier;

#[async_trait::async_trait]
impl KernelCredentialsNotifier for NoKernelNotifier {
    async fn notify_credentials_sync(&self, _vm: &JsObject, _slot_dir: &Path) {}
}

/// Unified RFPUB [`vm2_oauth::worker::RefreshPublisher`] for local standard slots, local
/// custom-erofs KVM slots, remote standard node slots, and remote custom-erofs KVM node slots.
///
/// Replaces the patch `0002` env-var custom-KVM refusal with first-class `KvmSlotAgentClient`
/// projection (local Unix socket + remote SSH `direct-streamlocal`) and enforces lock-safe
/// bounded retries (`total_budget <= 12s`, `per_attempt_timeout <= 10s`) inside the 60 s host lock.
pub struct ClusterRefreshPublisher {
    pub records: Arc<dyn SlotRecordLookup>,
    pub node_runtime: Option<Arc<NodeSlotRuntime>>,
    pub local_docker_socket: String,
    pub slot_env: vm2_slot::env::SlotEnv,
    pub notifier: Arc<dyn KernelCredentialsNotifier>,
    pub tries: usize,
    pub retry_delay: Duration,
    pub per_attempt_timeout: Duration,
    pub total_budget: Duration,
}

impl ClusterRefreshPublisher {
    pub fn new(
        records: Arc<dyn SlotRecordLookup>,
        node_runtime: Option<Arc<NodeSlotRuntime>>,
    ) -> Self {
        Self {
            records,
            node_runtime,
            local_docker_socket: vm2_slot::docker_engine::DOCKER_SOCKET_PATH.to_string(),
            slot_env: vm2_slot::env::SlotEnv::from_process(),
            notifier: Arc::new(NoKernelNotifier),
            tries: 2,
            retry_delay: vm2_oauth::worker::DEFAULT_PUBLISH_RETRY_DELAY,
            per_attempt_timeout: vm2_oauth::worker::DEFAULT_PUBLISH_ATTEMPT_TIMEOUT,
            total_budget: vm2_oauth::worker::DEFAULT_PUBLISH_BUDGET,
        }
    }

    /// Single-attempt projection for interactive panel syncs (`tries = 1`, no retry backoff).
    pub async fn sync_for_panel(&self, vm_id: &str, slot_dir: &Path) -> Result<(), String> {
        self.publish_with_tries(vm_id, slot_dir, 1).await
    }

    async fn publish_once(
        &self,
        vm: &JsObject,
        slot_dir: &Path,
        attempt_timeout: Duration,
    ) -> Result<(), String> {
        let jv = JsValue::Object(vm.clone());
        if vm2_slot::kind::is_codex_vm(&jv) {
            return Ok(());
        }
        let is_custom_kvm = vm2_slot::kind::is_kvm_runtime(&jv)
            && vm2_slot::kind::is_custom_kvm_mode(
                &jv,
                &vm2_slot::kind::ModeOpts::default(),
                &self.slot_env,
            );
        let attempt_ms = attempt_timeout.as_millis().clamp(100, u64::MAX as u128) as u64;
        if NodeSlotRuntime::node_of(vm).is_some() {
            let rt = self
                .node_runtime
                .as_ref()
                .ok_or_else(|| "cluster_unavailable: node runtime not configured".to_string())?;
            if is_custom_kvm {
                let _ = rt
                    .sync_custom_kvm_credentials(vm, slot_dir, Some(attempt_ms))
                    .await?;
            } else {
                let _ = tokio::time::timeout(attempt_timeout, rt.sync_credentials(vm))
                    .await
                    .map_err(|_| {
                        format!(
                            "remote credential sync timed out after {}ms",
                            attempt_timeout.as_millis()
                        )
                    })??;
            }
        } else if is_custom_kvm {
            let docker_sock = self.local_docker_socket.clone();
            let vm_clone = vm.clone();
            let _ = push_custom_kvm_slot_credentials_local(
                vm,
                slot_dir,
                &AgentConnOverrides::default(),
                Some(attempt_ms),
                || async move {
                    let engine = vm2_slot::docker_engine::Engine::unix(Path::new(&docker_sock), "");
                    is_slot_container_running(&engine, &vm_clone).await
                },
            )
            .await
            .map_err(|e| format!("{}: {}", e.code, e.message))?;
        }
        self.notifier.notify_credentials_sync(vm, slot_dir).await;
        Ok(())
    }

    async fn publish_with_tries(
        &self,
        vm_id: &str,
        slot_dir: &Path,
        max_tries: usize,
    ) -> Result<(), String> {
        let Some(vm) = self.records.read_vm(vm_id) else {
            return Ok(());
        };
        let tries = max_tries.max(1);
        let deadline = Instant::now() + self.total_budget;
        let mut last_err = String::new();
        for attempt in 0..tries {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(if last_err.is_empty() {
                    format!(
                        "credential publish budget ({}ms) exhausted",
                        self.total_budget.as_millis()
                    )
                } else {
                    last_err
                });
            }
            let cap = self.per_attempt_timeout.min(remaining);
            match self.publish_once(&vm, slot_dir, cap).await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    last_err = e;
                    if attempt + 1 < tries {
                        let rem = deadline.saturating_duration_since(Instant::now());
                        if rem <= self.retry_delay {
                            break;
                        }
                        tokio::time::sleep(self.retry_delay).await;
                    }
                }
            }
        }
        Err(last_err)
    }
}

#[async_trait::async_trait]
impl vm2_oauth::worker::RefreshPublisher for ClusterRefreshPublisher {
    async fn after_refresh(
        &self,
        vm_id: &str,
        slot_dir: &Path,
        _refreshed: bool,
    ) -> Result<(), String> {
        self.publish_with_tries(vm_id, slot_dir, self.tries).await
    }
}
