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
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use vm2_cluster::docker_ssh::SshDockerConnector;
use vm2_crag::kvm::{AgentResult, ExecResult, GuestTransport};
use vm2_slot::docker_engine::UnixConnector;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::slot_agent::{
    AgentClient, AgentConnOverrides, AgentReply, AgentRpc, CallOpts, Content, PublishFile,
    RemoteAgentRpc, UnixAgentRpc, resolve_slot_agent_connection,
};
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

pub(crate) enum SlotAgentRpc {
    Unix(UnixAgentRpc),
    RelayLocal(RemoteAgentRpc<UnixConnector>),
    RelayNode(RemoteAgentRpc<SshDockerConnector>),
}

impl SlotAgentRpc {
    pub(crate) fn for_local(root: &Path, vm: &Value) -> Result<Self, (&'static str, &'static str)> {
        let vm_id = vm.get("id").and_then(Value::as_str).unwrap_or("");
        let conn = resolve_slot_agent_connection(root, vm_id, &AgentConnOverrides::default());
        if conn.socket_path.is_empty() {
            return Err((
                "agent_socket_missing",
                "KVM slot agent socket path is missing",
            ));
        }
        if conn.token.is_empty() {
            return Err(("agent_token_missing", "KVM slot agent token is missing"));
        }
        Ok(Self::Unix(UnixAgentRpc {
            socket_path: conn.socket_path,
            token: conn.token,
        }))
    }

    pub(crate) fn for_remote(docker: &SlotDocker, vm: &Value) -> Self {
        match docker {
            SlotDocker::Node(engine) => {
                Self::RelayNode(RemoteAgentRpc::for_vm((**engine).clone(), &js(vm)))
            }
            SlotDocker::Local(engine) => {
                Self::RelayLocal(RemoteAgentRpc::for_vm((**engine).clone(), &js(vm)))
            }
        }
    }

    pub(crate) fn for_vm(
        root: &Path,
        docker: &SlotDocker,
        vm: &Value,
    ) -> Result<Self, (&'static str, &'static str)> {
        if node_id(vm).is_some() {
            return Ok(Self::for_remote(docker, vm));
        }
        Self::for_local(root, vm)
    }
}

fn parse_publish_files(params: &Value) -> Result<Vec<PublishFile>, AgentResult> {
    let invalid = || AgentResult {
        ok: false,
        error: "invalid_payload".into(),
        result: Value::Null,
    };
    let Some(entries) = params.get("files").and_then(Value::as_array) else {
        return Err(invalid());
    };
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(rel) = entry.get("rel").and_then(Value::as_str) else {
            return Err(invalid());
        };
        let content = if let Some(b64) = entry
            .get("content_b64")
            .or_else(|| entry.get("contentB64"))
            .and_then(Value::as_str)
        {
            Content::Base64(b64.to_owned())
        } else if let Some(raw) = entry.get("content").and_then(Value::as_str) {
            Content::Bytes(raw.as_bytes().to_vec())
        } else {
            return Err(invalid());
        };
        let sha256 = entry
            .get("sha256")
            .and_then(Value::as_str)
            .map(str::to_owned);
        out.push(PublishFile {
            rel: rel.to_owned(),
            content,
            sha256,
        });
    }
    Ok(out)
}

async fn invoke_agent_op<R: AgentRpc>(
    client: &AgentClient<R>,
    op: &str,
    params: &Value,
) -> Result<AgentReply, AgentResult> {
    let opts = CallOpts::default();
    let scope = params.get("scope").and_then(Value::as_str);
    let reply = match op {
        "status" => client.status(&opts).await,
        "block" => {
            let reason = params.get("reason").and_then(Value::as_str).unwrap_or("");
            client.block(scope, reason, &opts).await
        }
        "clear" => client.clear(scope, &opts).await,
        "publish" => {
            let files = parse_publish_files(params)?;
            client.publish(scope, &files, &opts).await
        }
        "publish_universal" => {
            let files = parse_publish_files(params)?;
            client.publish_universal(scope, &files, &opts).await
        }
        _ => {
            let obj = match js(params) {
                JsValue::Object(o) => o,
                _ => JsObject::new(),
            };
            client.invoke(op, obj, &opts).await
        }
    };
    Ok(reply)
}

impl AgentRpc for SlotAgentRpc {
    async fn call(&self, op: &str, params: &JsObject, id: &str, timeout_ms: u64) -> AgentReply {
        match self {
            Self::Unix(rpc) => rpc.call(op, params, id, timeout_ms).await,
            Self::RelayLocal(rpc) => rpc.call(op, params, id, timeout_ms).await,
            Self::RelayNode(rpc) => rpc.call(op, params, id, timeout_ms).await,
        }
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
            let rpc = if node_id(vm).is_some() {
                let Ok(docker) = self.docker.docker_for(vm).await else {
                    return AgentResult {
                        error: "agent_unreachable".into(),
                        ..Default::default()
                    };
                };
                SlotAgentRpc::for_remote(&docker, vm)
            } else {
                match SlotAgentRpc::for_local(&self.project_root, vm) {
                    Ok(rpc) => rpc,
                    Err((code, _)) => {
                        return AgentResult {
                            error: code.into(),
                            ..Default::default()
                        };
                    }
                }
            };
            let reply = match invoke_agent_op(&AgentClient::new(rpc, None), op, &params).await {
                Ok(reply) => reply,
                Err(err) => return err,
            };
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::sync::Mutex;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;
    use vm2_slot::slot_agent::node_base64_decode;

    struct FailingDocker;

    impl DockerHosts for FailingDocker {
        fn docker_for<'a>(&'a self, _vm: &'a Value) -> BoxFut<'a, Result<SlotDocker, String>> {
            Box::pin(async { Err("node ssh down".into()) })
        }
    }

    async fn spawn_fake_agent(
        socket_path: &Path,
        expected_token: String,
        machine_id: String,
        recorded: Arc<Mutex<Vec<Value>>>,
    ) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(socket_path).unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let expected_token = expected_token.clone();
                let machine_id = machine_id.clone();
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: Value = serde_json::from_str(&line).unwrap();
                        assert_eq!(req["token"].as_str(), Some(expected_token.as_str()));
                        recorded.lock().unwrap().push(req.clone());
                        let id = req["id"].as_str().unwrap_or("");
                        let op = req["op"].as_str().unwrap_or("");
                        let resp = match op {
                            "status" => json!({
                                "id": id,
                                "ok": true,
                                "result": {
                                    "tmpfs_ok": true,
                                    "machine_id": machine_id,
                                }
                            }),
                            "block" | "clear" | "publish" | "publish_universal" => json!({
                                "id": id,
                                "ok": true,
                                "result": {}
                            }),
                            other => json!({
                                "id": id,
                                "ok": false,
                                "error": "unknown_op",
                                "message": other,
                            }),
                        };
                        let mut out = serde_json::to_string(&resp).unwrap();
                        out.push('\n');
                        let _ = writer.write_all(out.as_bytes()).await;
                    }
                });
            }
        })
    }

    #[tokio::test]
    async fn host_guest_transport_encodes_publish_and_universal_for_kin_slot_agent() {
        let root = std::env::temp_dir().join(format!(
            "vm2-hostports-crag-agent-{}",
            vm2_slot::slot_agent::new_request_id()
        ));
        let kvm_dir = root.join("vms").join("vm-enc").join("kvm");
        std::fs::create_dir_all(&kvm_dir).unwrap();
        let token = "a".repeat(64);
        std::fs::write(kvm_dir.join(".agent-token"), format!("{token}\n")).unwrap();
        let machine_id = "1234567890abcdef1234567890abcdef";
        let machine_hash = hex::encode(Sha256::digest(machine_id.as_bytes()));
        let recorded = Arc::new(Mutex::new(Vec::<Value>::new()));
        let agent_task = spawn_fake_agent(
            &kvm_dir.join("agent.sock"),
            token,
            machine_id.to_owned(),
            recorded.clone(),
        )
        .await;

        let transport = HostGuestTransport {
            docker: Arc::new(FailingDocker),
            project_root: root.clone(),
        };
        let vm = json!({
            "id": "vm-enc",
            "kernel": "crag-debian13",
            "runtime": { "type": "kvm" },
            "fingerprint": { "guest_machine_id": machine_id }
        });

        let device = json!({ "vm_id": "vm-enc", "machine_id_hash": machine_hash }).to_string();
        let permit = "CRAGL1.test-permit";

        let pub_res = transport
            .agent(
                &vm,
                "publish",
                json!({
                    "scope": "license",
                    "files": [
                        { "rel": "device.json", "content": device },
                        { "rel": "registration.code", "content": permit }
                    ]
                }),
            )
            .await;
        assert!(pub_res.ok, "publish failed: {:?}", pub_res);

        let uni_res = transport
            .agent(
                &vm,
                "publish_universal",
                json!({
                    "scope": "license",
                    "files": [
                        { "rel": "registration.code", "content": "CRAGU1.universal-permit" }
                    ]
                }),
            )
            .await;
        assert!(uni_res.ok, "publish_universal failed: {:?}", uni_res);

        let reqs = recorded.lock().unwrap().clone();
        assert_eq!(reqs.len(), 2);
        for (req, expected_op, expected_files) in [
            (
                &reqs[0],
                "publish",
                vec![
                    ("device.json", device.as_str()),
                    ("registration.code", permit),
                ],
            ),
            (
                &reqs[1],
                "publish_universal",
                vec![("registration.code", "CRAGU1.universal-permit")],
            ),
        ] {
            assert_eq!(req["op"], expected_op);
            assert_eq!(req["params"]["scope"], "license");
            let wire_files = req["params"]["files"].as_array().unwrap();
            assert_eq!(wire_files.len(), expected_files.len());
            for (wire, (rel, raw)) in wire_files.iter().zip(expected_files) {
                assert_eq!(wire["rel"], rel);
                assert!(
                    wire.get("content").is_none(),
                    "raw content must not be sent on wire"
                );
                let b64 = wire["content_b64"].as_str().expect("content_b64 missing");
                let sha = wire["sha256"].as_str().expect("sha256 missing");
                assert_eq!(node_base64_decode(b64), raw.as_bytes());
                assert_eq!(sha, hex::encode(Sha256::digest(raw.as_bytes())));
            }
        }

        agent_task.abort();
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn host_guest_transport_agent_errors_match_retry_contract() {
        let root = std::env::temp_dir().join(format!(
            "vm2-hostports-crag-err-{}",
            vm2_slot::slot_agent::new_request_id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let transport = HostGuestTransport {
            docker: Arc::new(FailingDocker),
            project_root: root.clone(),
        };

        // Node slot with unavailable docker host -> retryable agent_unreachable.
        let node_vm = json!({ "id": "vm-node", "node_id": "node-1", "runtime": { "type": "kvm" } });
        let node_res = transport.agent(&node_vm, "status", json!({})).await;
        assert!(!node_res.ok);
        assert_eq!(node_res.error, "agent_unreachable");

        // Local slot without .agent-token -> non-retryable agent_token_missing without touching docker.
        let local_vm = json!({ "id": "vm-local", "runtime": { "type": "kvm" } });
        let local_res = transport.agent(&local_vm, "status", json!({})).await;
        assert!(!local_res.ok);
        assert_eq!(local_res.error, "agent_token_missing");

        let _ = std::fs::remove_dir_all(root);
    }
}
