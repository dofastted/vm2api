//! vm2-crag's slot-side ports over the slot's own Docker host:
//!
//! * [`HostGuestTransport`] — `GuestTransport` (vm/kvm-crag-*.mjs): `docker container inspect`
//!   → Engine inspect, `slotExecArgv(... python3 -c ...)` → in-slot exec, kin-slot-agent RPC
//!   (local slots on `vms/<id>/kvm/agent.sock` with the slot token; node slots through the
//!   in-container relay, `createRemoteKvmAgentRpc`, the token never leaves the node);
//! * [`HostInventoryProbe`] — `InventoryProbe` (`createCragRuntimeInventory` probe):
//!   `observeWatchdogContainer` on the slot's host (1.5 s bound), the published kernel.json and
//!   the kernel `/health` from vm2-kernelops' `SlotKernelHealth`.
//!
//! vm2-panel P8 has local-daemon versions (`p8::wiring::DockerGuestTransport`,
//! `DockerInventoryProbe`); these reuse their pure helpers (`observe_state`,
//! `published_config`) and add the cluster-node path (Node's `slotHost(vm).dockerApi()` /
//! `dockerEnv()`), where the P8 ones would answer "unknown" / fail for a node slot.

use crate::BoxFut;
use crate::host::{DockerHosts, SlotDocker, node_id};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use vm2_crag::kvm::{AgentResult, ExecResult, GuestTransport};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::slot_agent::{AgentConnOverrides, AgentReply, AgentRpc, UnixAgentRpc};
use vm2_slot::slot_exec::{SlotExecOpts, SlotRun};

fn js(v: &Value) -> JsValue {
    from_serde(v)
}

fn fail(stderr: impl Into<String>, code: Option<i32>) -> ExecResult {
    ExecResult {
        ok: false,
        code,
        stdout: String::new(),
        stderr: stderr.into(),
    }
}

/// The KVM CRAG projection's transport.
pub struct HostGuestTransport {
    pub docker: Arc<dyn DockerHosts>,
    pub project_root: PathBuf,
}

impl HostGuestTransport {
    async fn agent_call(&self, vm: &Value, op: &str, params: &JsObject) -> AgentReply {
        let id = vm2_slot::slot_agent::new_request_id();
        let timeout = vm2_slot::slot_agent::AGENT_DEFAULT_TIMEOUT_MS;
        if node_id(vm).is_some() {
            return match self.docker.docker_for(vm).await {
                Ok(SlotDocker::Node(e)) => {
                    vm2_slot::slot_agent::RemoteAgentRpc::for_vm((*e).clone(), &js(vm))
                        .call(op, params, &id, timeout)
                        .await
                }
                Ok(SlotDocker::Local(e)) => {
                    vm2_slot::slot_agent::RemoteAgentRpc::for_vm((*e).clone(), &js(vm))
                        .call(op, params, &id, timeout)
                        .await
                }
                Err(m) => AgentReply(
                    JsObject::new()
                        .with("ok", false)
                        .with("id", id.as_str())
                        .with("error", "agent_unavailable")
                        .with("message", m),
                ),
            };
        }
        let vm_id = vm.get("id").and_then(Value::as_str).unwrap_or("");
        let conn = vm2_slot::slot_agent::resolve_slot_agent_connection(
            &self.project_root,
            vm_id,
            &AgentConnOverrides::default(),
        );
        UnixAgentRpc {
            socket_path: conn.socket_path,
            token: conn.token,
        }
        .call(op, params, &id, timeout)
        .await
    }
}

impl GuestTransport for HostGuestTransport {
    fn running<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, ExecResult> {
        Box::pin(async move {
            let container = vm2_slot::slot_exec::slot_exec_container(&js(vm));
            if container.is_empty() {
                return fail("invalid container", Some(1));
            }
            let docker = match self.docker.docker_for(vm).await {
                Ok(d) => d,
                Err(m) => return fail(m, None),
            };
            let fut = docker.inspect_container(&container);
            match tokio::time::timeout(Duration::from_secs(3), fut).await {
                Ok(Ok(Some(doc))) => {
                    let running = doc
                        .get("State")
                        .and_then(|s| s.get("Running"))
                        .is_some_and(vm2_gemini_admin::jsv::truthy);
                    ExecResult {
                        ok: true,
                        code: Some(0),
                        stdout: if running { "true" } else { "false" }.into(),
                        stderr: String::new(),
                    }
                }
                // Only an Engine 404 naming the container: the CLI's `No such object`.
                Ok(Ok(None)) => fail(format!("Error: No such object: {container}"), Some(1)),
                Ok(Err(e)) => fail(e.message, None),
                Err(_) => fail("docker inspect timeout", None),
            }
        })
    }

    fn guest_python<'a>(
        &'a self,
        vm: &'a Value,
        script: &'a str,
        args: &'a [String],
        input: Option<&'a str>,
        timeout_ms: u64,
    ) -> BoxFut<'a, ExecResult> {
        Box::pin(async move {
            let docker = match self.docker.docker_for(vm).await {
                Ok(d) => d,
                Err(m) => return fail(m, None),
            };
            let mut argv = vec!["python3".to_string(), "-c".into(), script.to_string()];
            argv.extend(args.iter().cloned());
            let run = SlotRun {
                argv,
                opts: SlotExecOpts {
                    user: Some("0".into()),
                    interactive: true,
                    ..SlotExecOpts::default()
                },
                stdin: input.map(|s| s.as_bytes().to_vec()),
                timeout: Duration::from_millis(timeout_ms),
                max_output: 1 << 20,
            };
            match docker.run_in_slot(vm, &run).await {
                Ok(c) => ExecResult {
                    ok: c.exit_code == 0,
                    code: Some(c.exit_code as i32),
                    stdout: c.stdout_text(),
                    stderr: c.stderr_text(),
                },
                Err(e) => fail(e.message, None),
            }
        })
    }

    fn agent<'a>(&'a self, vm: &'a Value, op: &'a str, params: Value) -> BoxFut<'a, AgentResult> {
        Box::pin(async move {
            let params = match js(&params) {
                JsValue::Object(o) => o,
                _ => JsObject::new(),
            };
            let reply = self.agent_call(vm, op, &params).await;
            AgentResult {
                ok: reply.ok(),
                error: if reply.ok() {
                    String::new()
                } else {
                    reply.error()
                },
                result: reply.result().map(to_serde).unwrap_or(Value::Null),
            }
        })
    }
}

/// The runtime inventory's probe on each slot's own host.
pub struct HostInventoryProbe {
    pub docker: Arc<dyn DockerHosts>,
    /// vm2-kernelops `SlotKernelHealth` (list, dataplane, run dir, `/health`, license check).
    pub kernel: Arc<dyn vm2_panel::p8::wiring::KernelHealth>,
    /// `exec.runRoot` (`KIN_SLOT_RUN_ROOT`), part of the cache key.
    pub run_root: String,
}

fn unknown() -> vm2_crag::inventory::Physical {
    vm2_crag::inventory::Physical {
        state: "unknown".into(),
        restart_disabled: false,
    }
}

impl vm2_crag::inventory::InventoryProbe for HostInventoryProbe {
    fn list_targets(&self) -> BoxFut<'_, Result<Vec<Value>, String>> {
        Box::pin(async move { Ok(self.kernel.list_targets()) })
    }
    fn selects_crag(&self, vm: &Value) -> bool {
        self.kernel.selects_crag(vm)
    }
    fn is_native_node(&self, vm: &Value) -> bool {
        self.kernel.is_native_node(vm)
    }
    fn published_config(&self, vm: &Value) -> (String, bool) {
        let path = self.kernel.run_dir(vm).map(|d| d.join("kernel.json"));
        vm2_panel::p8::wiring::published_config(path.as_deref())
    }
    fn run_root(&self) -> String {
        self.run_root.clone()
    }
    /// `observeWatchdogContainer(vm)`: daemon / transport failures are `unknown`, never
    /// evidence of a dead container; `missing` only on the Engine 404 naming it.
    fn observe<'a>(
        &'a self,
        vm: &'a Value,
    ) -> BoxFut<'a, Result<vm2_crag::inventory::Physical, String>> {
        Box::pin(async move {
            let name = vm2_slot::slot_exec::slot_exec_container(&js(vm));
            if name.is_empty() {
                return Ok(unknown());
            }
            let observe = async {
                let docker = self.docker.docker_for(vm).await.ok()?;
                match docker.inspect_container(&name).await {
                    Ok(doc) => Some(vm2_panel::p8::wiring::observe_state(
                        doc.map(|d| from_serde(&d)).as_ref(),
                    )),
                    Err(_) => None,
                }
            };
            match tokio::time::timeout(Duration::from_millis(1500), observe).await {
                Ok(Some(p)) => Ok(p),
                _ => Ok(unknown()),
            }
        })
    }
    fn health<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Option<(Value, bool)>> {
        self.kernel.health(vm)
    }
    fn check_license(&self, vm: &Value) -> Value {
        self.kernel.check_license(vm)
    }
}
