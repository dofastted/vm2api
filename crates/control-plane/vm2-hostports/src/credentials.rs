//! Host-side RFPUB credential publishing, custom-erofs KVM agent projection (local Unix +
//! remote SSH `direct-streamlocal`), and real credential wiping for both local and cluster-node
//! slots.
//!
//! Connects Wave 3.1's [`vm2_cluster::node_runtime::ClusterRefreshPublisher`],
//! [`vm2_slot::slot_agent::KvmSlotAgentClient`], and
//! [`vm2_cluster::node_runtime::NodeSlotRuntime::wipe_credentials`] into one production service
//! consumed by `vm2-panel` (P6 credential routes) and `vm2-oauth` (worker refresh publisher).

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tracing::warn;
use vm2_cluster::node_runtime::{
    ClusterRefreshPublisher, KernelCredentialsNotifier, NodeSlotRuntime, SlotRecordLookup,
};
use vm2_slot::env::SlotEnv;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::from_serde;
use vm2_slot::slot_agent::{
    AgentConnOverrides, CallOpts, KvmSlotAgentClient, UnixAgentRpc, cleanup_outcome,
    resolve_slot_agent_connection,
};
use vm2_slot::vm_file::VmStore;

/// [`SlotRecordLookup`] backed by the shared [`VmStore`].
pub struct VmStoreLookup {
    pub vm_store: Arc<VmStore>,
}

impl SlotRecordLookup for VmStoreLookup {
    fn read_vm(&self, vm_id: &str) -> Option<JsObject> {
        self.vm_store.read(vm_id).ok().flatten()
    }
}

/// Best-effort post-push notification over a slot's kernel UDS socket so running kernels
/// invalidate in-memory credential caches immediately: `notifyRustKernelCredentialsSync`
/// (`src/lib/transport/rust-kernel-client.mjs:129`) = `POST /internal/v1/credentials/sync` with
/// `{"reason":"panel_sync"}` and the internal token (`requireInternalToken: true`: no token, no
/// request), falling back to `<slot_dir>/run/kernel.sock`.
pub struct UdsKernelCredentialsNotifier {
    pub project_root: PathBuf,
    pub timeout: Duration,
}

impl UdsKernelCredentialsNotifier {
    pub fn new(project_root: PathBuf) -> Self {
        Self {
            project_root,
            timeout: Duration::from_millis(2_000),
        }
    }
}

#[async_trait::async_trait]
impl KernelCredentialsNotifier for UdsKernelCredentialsNotifier {
    async fn notify_credentials_sync(&self, vm: &JsObject, slot_dir: &Path) {
        let vm_val = vm2_slot::json_bridge::to_serde(&JsValue::Object(vm.clone()));
        let exec = vm2_kernelops::health::KernelExec::new(&self.project_root, &vm_val);
        let paths = vm2_kernelops::health::kernel_paths(&exec);
        let socket_path = paths
            .socket_path
            .unwrap_or_else(|| slot_dir.join("run").join("kernel.sock"));
        if !socket_path.exists() {
            return;
        }
        let token = paths
            .token_path
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|t| t.trim().to_owned())
            .unwrap_or_default();
        if token.is_empty() {
            return;
        }
        let fut = async move {
            let Ok(mut stream) = UnixStream::connect(&socket_path).await else {
                return;
            };
            const BODY: &str = r#"{"reason":"panel_sync"}"#;
            let req = format!(
                "POST /internal/v1/credentials/sync HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\nX-Kin-Internal-Token: {token}\r\nX-Internal-Token: {token}\r\n\r\n{BODY}",
                BODY.len()
            );
            if stream.write_all(req.as_bytes()).await.is_err() {
                return;
            }
            let _ = stream.shutdown().await;
            let mut sink = [0u8; 256];
            let _ = stream.read(&mut sink).await;
        };
        let _ = tokio::time::timeout(self.timeout, fut).await;
    }
}

/// Unified host-side credential sync & wipe service for local and remote slots (including
/// custom-erofs KVM guests via `KvmSlotAgentClient`).
pub struct HostCredentialsService {
    pub project_root: PathBuf,
    pub vm_store: Arc<VmStore>,
    pub node_runtime: Option<Arc<NodeSlotRuntime>>,
    pub publisher: Arc<ClusterRefreshPublisher>,
    pub slot_env: SlotEnv,
}

impl HostCredentialsService {
    pub fn new(
        project_root: PathBuf,
        vm_store: Arc<VmStore>,
        node_runtime: Option<Arc<NodeSlotRuntime>>,
    ) -> Self {
        let lookup: Arc<dyn SlotRecordLookup> = Arc::new(VmStoreLookup {
            vm_store: Arc::clone(&vm_store),
        });
        let mut publisher = ClusterRefreshPublisher::new(lookup, node_runtime.clone());
        publisher.notifier = Arc::new(UdsKernelCredentialsNotifier::new(project_root.clone()));
        Self {
            project_root,
            vm_store,
            node_runtime,
            publisher: Arc::new(publisher),
            slot_env: SlotEnv::from_process(),
        }
    }

    /// Return the shared [`vm2_oauth::worker::RefreshPublisher`] wired into `vm2-oauth`'s
    /// single-writer worker refresh pipeline.
    pub fn refresh_publisher(&self) -> Arc<dyn vm2_oauth::worker::RefreshPublisher> {
        Arc::clone(&self.publisher) as Arc<dyn vm2_oauth::worker::RefreshPublisher>
    }

    /// Single-attempt credential sync for interactive panel actions (local custom-erofs KVM,
    /// remote standard node slot, or remote custom-erofs KVM via SSH `direct-streamlocal`).
    pub async fn sync_slot_credentials(&self, vm_id: &str, slot_dir: &Path) -> Result<(), String> {
        self.publisher.sync_for_panel(vm_id, slot_dir).await
    }

    /// Genuinely wipe credentials for a slot on both the local control-plane filesystem and
    /// any live execution host:
    /// - local standard slot: deletes `cli-home/.claude/{credentials.json,.credentials.json}`,
    ///   `cli-home/.claude.json`, and wipes session/telemetry state;
    /// - local custom-erofs KVM slot: also invokes `wipe_slot_credentials` on the local
    ///   `kin-slot-agent` over `<slot_dir>/kvm/agent.sock`;
    /// - remote cluster-node slot: also invokes [`NodeSlotRuntime::wipe_credentials`] over SSH
    ///   (which removes remote node files and calls remote `kin-slot-agent` via SSH
    ///   `direct-streamlocal` when custom-erofs KVM).
    pub async fn wipe_credentials(&self, vm: &Value) -> Result<Vec<String>, String> {
        let JsValue::Object(vm_obj) = from_serde(vm) else {
            return Err("invalid vm record".to_owned());
        };
        let vm_id = vm_obj
            .get("id")
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string)
            .unwrap_or_default();
        if vm_id.is_empty() {
            return Err("vm id missing".to_owned());
        }
        let jv = JsValue::Object(vm_obj.clone());
        let is_custom_kvm = vm2_slot::kind::is_kvm_runtime(&jv)
            && vm2_slot::kind::is_custom_kvm_mode(
                &jv,
                &vm2_slot::kind::ModeOpts::default(),
                &self.slot_env,
            );

        let slot_dir = self.project_root.join("vms").join(&vm_id);
        let mut wiped = wipe_local_slot_credential_files(&slot_dir);

        if NodeSlotRuntime::node_of(&vm_obj).is_some() {
            let rt = self.node_runtime.as_ref().ok_or_else(|| {
                "cluster_unavailable: node runtime not configured for wipe_credentials".to_owned()
            })?;
            let remote_wiped = rt.wipe_credentials(&vm_obj, is_custom_kvm).await?;
            wiped.extend(remote_wiped);
        } else if is_custom_kvm {
            let conn = resolve_slot_agent_connection(
                &self.project_root,
                &vm_id,
                &AgentConnOverrides::default(),
            );
            if !conn.socket_path.is_empty()
                && Path::new(&conn.socket_path).exists()
                && !conn.token.is_empty()
            {
                let client = KvmSlotAgentClient::new(
                    UnixAgentRpc {
                        socket_path: conn.socket_path,
                        token: conn.token,
                    },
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
                if mapped.get("skipped") != Some(&JsValue::Bool(true)) {
                    wiped.push("kvm:guest_credentials".to_owned());
                }
            }
        }

        if let Err(e) = self.notify_credentials_wiped(&vm_obj, &slot_dir).await {
            warn!(vm_id = %vm_id, error = %e, "best-effort post-wipe credentials sync notice failed");
        }
        Ok(wiped)
    }

    async fn notify_credentials_wiped(&self, vm: &JsObject, slot_dir: &Path) -> Result<(), String> {
        self.publisher
            .notifier
            .notify_credentials_sync(vm, slot_dir)
            .await;
        Ok(())
    }
}

fn wipe_local_slot_credential_files(slot_dir: &Path) -> Vec<String> {
    let mut wiped = Vec::new();
    let home = slot_dir.join("cli-home");
    for rel in [
        ".claude/credentials.json",
        ".claude/.credentials.json",
        ".claude.json",
        ".codex/auth.json",
    ] {
        let path = home.join(rel);
        if path.symlink_metadata().is_ok() {
            if std::fs::remove_file(&path).is_ok() {
                wiped.push(rel.to_owned());
            }
        }
    }
    wiped.extend(vm2_oauth::credfile::wipe_slot_session_and_telemetry_state(
        slot_dir,
    ));
    wiped
}
