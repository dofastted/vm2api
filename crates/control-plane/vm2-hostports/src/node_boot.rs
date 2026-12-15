//! vm2-cluster's [`NodeBootEnv`] (what a node boot reads from the rest of vm2d), built from the
//! existing pieces:
//!
//! * `write_worker_files` — vm2-slot `kernel_config::write_worker_files` with
//!   `node_boot::node_host_shape()` (`transparent: true`, the routing given);
//! * `live_wrap_files` — `pushLiveWrap`'s file list (remote-slot-files.mjs:412-447) from
//!   vm2-kernelops' `WrapFiles` (`describeKernelPayload`, `cliPayloadPath`, `glibc239/`);
//! * `crag_payload` — [`crag_slot_payload`] (`cragSlotPayload`, slot-image.mjs:56-108) over
//!   vm2-crag's package env and `verify_crag_v2_tree`;
//! * `slot_binaries` — `kin-egress` for `slot-bin/` (no `kin-worker`: H-22);
//! * `subscription_files` — vm2-crag `FsLicense::read_subscription_files`
//!   (`readCragClusterSubscription`: Docker node slots only);
//! * `publish_kvm_crag_license` / `project_crag_universal` — vm2-crag + the S6c remote grant.

use crate::BoxFut;
use serde_json::Value;
use sha2::Digest;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use vm2_cluster::crag_publish::SubscriptionFiles;
use vm2_cluster::error::{ClusterError, ClusterResult};
use vm2_cluster::node_boot::NodeBootEnv;
use vm2_cluster::node_files::BinFile;
use vm2_slot::env::SlotEnv;
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::json_bridge::to_serde;

/// `cragV2KernelWrapperScript()`.
pub fn crag_v2_kernel_wrapper_script() -> String {
    "#!/bin/sh\nDIR=$(CDPATH= cd -- \"$(dirname -- \"$0\")\" && pwd)\nexec \"$DIR/crag-v2/crag-v2\" \"$@\"\n"
        .to_owned()
}

fn hex_sha(b: &[u8]) -> String {
    hex::encode(sha2::Sha256::digest(b))
}

/// One file of `cragSlotPayload` (`name` relative to the image root).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CragFile {
    pub name: String,
    pub body: Option<Vec<u8>>,
    pub src: Option<PathBuf>,
    pub mode: u32,
    pub sha256: String,
}

/// `cragSlotPayload(projectRoot, { required })` (amd64, bundled tree): `Ok(None)` = no package
/// and not required.
pub fn crag_slot_payload(
    package: &vm2_crag::package::FsPackageTrust,
    required: bool,
    custom_os: bool,
) -> ClusterResult<Option<(Vec<CragFile>, String)>> {
    let env = package.env();
    let root = env
        .package_root("amd64")
        .map_err(|e| ClusterError::new(500, "slot_payload_invalid", e))?;
    let Some(root) = root else {
        if !required {
            return Ok(None);
        }
        return Err(ClusterError::new(
            500,
            "slot_payload_missing",
            "CRAG v2 缺失",
        ));
    };
    let mut opts = vm2_crag::package::VerifyOpts::new("amd64");
    if custom_os {
        opts.allow_unbundled_store = true;
        opts.shared_claude_store_root = env.shared_store_dir();
    }
    let verified = vm2_crag::package::verify_crag_v2_tree(&root, &opts, package.digests())
        .map_err(|e| {
            let missing = e.code == "crag_v2_package_missing";
            ClusterError::new(
                500,
                if missing {
                    "slot_payload_missing"
                } else {
                    "slot_payload_invalid"
                },
                e.error,
            )
        })?;
    let wrapper = crag_v2_kernel_wrapper_script().into_bytes();
    let mut digest = sha2::Sha256::new();
    digest.update(&wrapper);
    let mut files = vec![CragFile {
        name: "opt/kin/crag-kernel".into(),
        sha256: hex_sha(&wrapper),
        body: Some(wrapper),
        src: None,
        mode: 0o755,
    }];
    let manifest = std::fs::read(root.join("manifest.json"))
        .map_err(|e| ClusterError::new(500, "slot_payload_invalid", e.to_string()))?;
    let msha = hex_sha(&manifest);
    files.push(CragFile {
        name: "opt/kin/crag-v2/manifest.json".into(),
        body: Some(manifest),
        src: None,
        mode: 0o644,
        sha256: msha.clone(),
    });
    digest.update(b"manifest.json");
    digest.update(msha.as_bytes());
    let mut rels: Vec<(String, String)> = verified
        .manifest
        .get("sha256")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_owned()))
                .collect()
        })
        .unwrap_or_default();
    // `Object.keys(...).sort()`: UTF-16 code unit order (manifest names are ASCII).
    rels.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
    for (rel, sha) in rels {
        digest.update(rel.as_bytes());
        digest.update(sha.as_bytes());
        let executable = rel == "crag-v2" || rel.ends_with("/claude");
        files.push(CragFile {
            name: format!("opt/kin/crag-v2/{rel}"),
            body: None,
            src: Some(root.join(&rel)),
            mode: if executable { 0o755 } else { 0o644 },
            sha256: sha,
        });
    }
    Ok(Some((files, hex::encode(digest.finalize()))))
}

/// `pushLiveWrap`'s files: `Ok(None)` = kernel missing and not required.
pub fn live_wrap_files(
    wrap: &vm2_kernelops::wrap::WrapFiles,
    required: bool,
) -> Result<Option<Vec<BinFile>>, (String, String)> {
    let missing = || {
        (
            "kernel_package_missing".to_owned(),
            "请先拉取 cli-node 内核".to_owned(),
        )
    };
    let dir = wrap.template_dir().map_err(|v| {
        (
            v["code"]
                .as_str()
                .unwrap_or("kernel_cache_invalid")
                .to_owned(),
            v["error"].as_str().unwrap_or("").to_owned(),
        )
    })?;
    let kernel = wrap.describe_kernel_payload(&dir).map_err(|v| {
        (
            v["code"]
                .as_str()
                .unwrap_or("kernel_cache_invalid")
                .to_owned(),
            v["error"].as_str().unwrap_or("").to_owned(),
        )
    })?;
    let kpath = kernel["path"].as_str().unwrap_or("");
    if kpath.is_empty() {
        return if required { Err(missing()) } else { Ok(None) };
    }
    let mut files = vec![
        BinFile {
            rel: "kin-kernel".into(),
            body: Some(vm2_kernelops::wrap::wrap_kernel_wrapper_script().into_bytes()),
            src: None,
            mode: 0o755,
            sha256: None,
        },
        BinFile {
            rel: "kin-kernel.bin".into(),
            body: None,
            src: Some(PathBuf::from(kpath)),
            mode: 0o755,
            sha256: None,
        },
    ];
    for name in ["cli-node", "cc-node"] {
        let p = wrap.cli_payload_path(name, &dir);
        if !p.is_file() {
            if required && name == "cli-node" {
                return Err(("kernel_package_missing".into(), "cli-node 缺失".into()));
            }
            continue;
        }
        files.push(BinFile {
            rel: name.into(),
            body: None,
            src: Some(p),
            mode: 0o755,
            sha256: None,
        });
    }
    let glibc = dir.join(vm2_kernelops::wrap::WRAP_GLIBC_DIR);
    if glibc.is_dir() {
        let mut names: Vec<String> = std::fs::read_dir(&glibc)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .filter(|e| e.path().is_file())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        for n in names {
            files.push(BinFile {
                rel: format!("{}/{n}", vm2_kernelops::wrap::WRAP_GLIBC_DIR),
                body: None,
                src: Some(glibc.join(&n)),
                mode: 0o755,
                sha256: None,
            });
        }
    }
    Ok(Some(files))
}

/// `persistVmRuntime`-style write of `vm.machine` (vm id, machine).
pub type PersistMachine = Arc<dyn Fn(&str, &Value) + Send + Sync>;
/// After a credential push: strip a local emailed credential, mirror presence (vm, emailed).
pub type AfterCredentials = Arc<dyn Fn(&Value, bool) + Send + Sync>;

/// Remote-grant projection of a cluster slot (S6c `ClusterRemoteGrant`).
pub type RemoteGrantFn = Arc<dyn vm2_panel::p8::wiring::RemoteGrant>;

/// The production [`NodeBootEnv`].
pub struct HostNodeBootEnv {
    pub env: SlotEnv,
    pub project_root: PathBuf,
    /// `resolveSlotRouting(projectRoot, routing)`.
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
    pub wrap: vm2_kernelops::wrap::WrapFiles,
    pub package: Arc<vm2_crag::package::FsPackageTrust>,
    pub license: Arc<vm2_crag::license::slot::FsLicense>,
    /// `projectRemoteGrant(vm, code)` for `projectCragUniversalVm` of a node slot.
    pub remote_grant: Option<RemoteGrantFn>,
    /// How a node KVM guest is reached (`slotExecArgv` on the node's daemon, I2c H-4); `None` =
    /// node KVM licence publication refused.
    pub guest: Option<Arc<dyn vm2_crag::kvm::GuestTransport>>,
    /// In-flight node licence publications by slot instance (`publishing`, I2c H-4).
    pub publishing: Arc<NodeLicensePublishing>,
    /// `resolveEgressBin({ cluster: true })` (Go `kin-egress` or `kin-proxy`).
    pub egress_bin: PathBuf,
    pub egress_go: bool,
    pub pool_config: Option<vm2_slot::jscompat_local::json::JsObject>,
    pub ipv6: bool,
    pub allow_tcg: bool,
    /// Persist `vm.machine` backfilled from a running KVM container.
    pub persist_machine: PersistMachine,
    /// After a credential push (strip local email, mirror presence).
    pub after_credentials: AfterCredentials,
    pub now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl HostNodeBootEnv {
    fn ctx_routing(&self) -> JsValue {
        vm2_slot::json_bridge::from_serde(&(self.routing)())
    }
}

impl NodeBootEnv for HostNodeBootEnv {
    fn env(&self) -> &SlotEnv {
        &self.env
    }
    fn project_root(&self) -> PathBuf {
        self.project_root.clone()
    }
    fn routing(&self) -> JsValue {
        self.ctx_routing()
    }
    fn write_worker_files(&self, vm: &JsValue) -> Result<(), String> {
        let root = self.project_root.to_string_lossy().to_string();
        let routing = self.ctx_routing();
        let ctx = vm2_slot::kernel_config::KernelCtx {
            project_root: &root,
            env: &self.env,
            routing_file: None,
            model_policy_models: None,
            process_arch: if cfg!(target_arch = "aarch64") {
                "arm64"
            } else {
                "x64"
            },
            dev_kvm: false,
            vhost_vsock_usable: false,
            crag_claude_version: crate::slothost::DEFAULT_CRAG_CLAUDE_VERSION,
            host: vm2_cluster::node_boot::node_host_shape(),
            privilege: vm2_slot::runfiles::Privilege::current(),
        };
        let owner = vm2_slot::owner::runtime_file_owner(vm, &self.env);
        vm2_slot::kernel_config::write_worker_files(
            &ctx,
            vm,
            Some(vm),
            &vm2_slot::kernel_config::WorkerOpts {
                transparent: Some(true),
                routing: Some(routing),
                ipv6_enabled: self.ipv6,
                ..Default::default()
            },
            owner,
            &vm2_slot::util::SystemClock,
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }
    fn live_wrap_files(&self, required: bool) -> Result<Option<Vec<BinFile>>, (String, String)> {
        live_wrap_files(&self.wrap, required)
    }
    fn publish_kvm_crag_license<'a>(
        &'a self,
        vm: &'a JsValue,
    ) -> vm2_cluster::ssh::session::BoxFut<'a, Result<(), String>> {
        // Node `publishKvmCragLicense(projectRoot, vm, { force: true })` for a node KVM slot
        // (kvm-crag-license.mjs:39, I2c H-4).
        Box::pin(async move {
            let Some(guest) = self.guest.as_ref() else {
                return Err("kvm_crag_license_remote_unwired".to_owned());
            };
            publish_node_kvm_license(
                &self.project_root,
                &self.env,
                self.license.as_ref(),
                guest.as_ref(),
                &self.publishing,
                &to_serde(vm),
            )
            .await
            .map(|_| ())
        })
    }
    fn crag_payload(&self, required: bool) -> ClusterResult<Option<(Vec<BinFile>, String)>> {
        let custom = self.package.env().custom_os_runtime_mode();
        Ok(
            crag_slot_payload(&self.package, required, custom)?.map(|(files, digest)| {
                (
                    files
                        .into_iter()
                        .map(|f| BinFile {
                            rel: f
                                .name
                                .strip_prefix("opt/kin/")
                                .unwrap_or(&f.name)
                                .to_owned(),
                            body: f.body,
                            src: f.src,
                            mode: f.mode,
                            sha256: Some(f.sha256),
                        })
                        .collect(),
                    digest,
                )
            }),
        )
    }
    /// `pushSlotBinaries`' `SLOT_BINARIES` (remote-slot-files.mjs:74) minus `kin-worker` (H-22:
    /// no node slot runs it). An old `slot-bin/kin-worker` on a node is left as it is: the push
    /// never deletes, the mount is read-only and nothing executes it.
    fn slot_binaries(&self) -> Vec<(String, Option<Vec<u8>>)> {
        vec![("kin-egress".into(), std::fs::read(&self.egress_bin).ok())]
    }
    fn egress_engine_go(&self) -> bool {
        self.egress_go
    }
    fn pool_config(&self) -> Option<vm2_slot::jscompat_local::json::JsObject> {
        self.pool_config.clone()
    }
    fn ipv6_enabled(&self) -> bool {
        self.ipv6
    }
    fn subscription_files(&self, vm: &JsValue) -> Option<SubscriptionFiles> {
        // `readCragClusterSubscription`: node Docker slots only.
        let v = to_serde(vm);
        if crate::host::node_id(&v).is_none() || vm2_slot::kind::is_kvm_runtime(vm) {
            return None;
        }
        let f = self.license.read_subscription_files(&v).ok()??;
        let s = |k: &str| f.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
        Some(SubscriptionFiles {
            device: s("device"),
            permit: s("permit"),
            host_id: s("hostId"),
            entitlement: s("entitlement"),
        })
    }
    fn project_crag_universal(&self, vm: &JsValue) {
        // `projectCragUniversalVm` (fire and forget: the boot only awaits it in Node to order the
        // grant before the kernel restart; a failed projection surfaces as a license check).
        let v = to_serde(vm);
        let Ok(Some(code)) = self.license.read_universal_code() else {
            return;
        };
        if crate::host::node_id(&v).is_some() {
            if let Some(g) = self.remote_grant.clone() {
                tokio::spawn(async move {
                    if let Err(e) = g.project(&v, &code).await {
                        tracing::warn!(error = %e, "[crag] remote grant projection failed");
                    }
                });
            }
            return;
        }
        let _ = self.license.project_local_grant(&v, &code);
    }
    fn persist_machine(&self, vm_id: &str, machine: &JsValue) {
        (self.persist_machine)(vm_id, &to_serde(machine))
    }
    fn after_credentials_push(&self, vm: &JsValue, emailed: bool) {
        (self.after_credentials)(&to_serde(vm), emailed)
    }
    fn now_ms(&self) -> i64 {
        (self.now_ms)()
    }
    fn allow_tcg(&self) -> bool {
        self.allow_tcg
    }
}

/// `BoxFut` re-export for wiring code that builds the closures.
pub type Fut<'a, T> = BoxFut<'a, T>;

// ------------------------------------------------------------------- node KVM licence (I2c H-4)

/// `publishing` / `published` of kvm-crag-license.mjs (per slot instance: project, node, id,
/// container id, start time).
#[derive(Default)]
pub struct NodeLicensePublishing {
    inner: std::sync::Mutex<NodeLicenseState>,
}

#[derive(Default)]
struct NodeLicenseState {
    /// key → digest of the publication in flight.
    active: std::collections::HashMap<String, String>,
    /// key → digest last published (bounded at 1024 like Node's `published`).
    published: std::collections::HashMap<String, String>,
    order: std::collections::VecDeque<String>,
}

/// `publishKvmCragLicense(projectRoot, vm, { force: true })` for a node slot (kvm-crag-license.mjs:39,
/// the branch after the local and custom-erofs ones): `readKvmCragLicense` → `false` when there
/// is none; else the guest licence script (`docker/kin-kvm/guest/kin-crag-license`) runs as root in
/// the guest through `slotExecArgv` on the node's daemon with `JSON.stringify(files)` on stdin
/// (4 s). A second publication of the same slot instance with other bytes while one is in flight
/// is refused (`crag_guest_license_changed`); with the same bytes it waits for the first one and
/// publishes again (Node shares the first one's promise; the guest write is idempotent).
/// A custom-erofs node guest (agent RPC, `publishRemoteCustomKvmCragLicense`) is refused: none in
/// production (DIFFERENCES H-4 / H-5).
pub async fn publish_node_kvm_license(
    project_root: &Path,
    env: &SlotEnv,
    license: &dyn vm2_crag::kvm::GuestFiles,
    guest: &dyn vm2_crag::kvm::GuestTransport,
    state: &NodeLicensePublishing,
    vm: &Value,
) -> Result<bool, String> {
    publish_node_kvm_license_with(project_root, env, license, guest, state, vm, true).await
}

/// [`publish_node_kvm_license`] with Node's `force` option: without it a slot instance whose last
/// publication carried the same bytes answers `true` without running the guest script again
/// (`if (!force && published.get(key) === digest) return true`) — the admission of every
/// request on a node KVM slot (`admitOnce` → `publishKvmBinding(projectRoot, vm)`) takes this path.
pub async fn publish_node_kvm_license_with(
    project_root: &Path,
    env: &SlotEnv,
    license: &dyn vm2_crag::kvm::GuestFiles,
    guest: &dyn vm2_crag::kvm::GuestTransport,
    state: &NodeLicensePublishing,
    vm: &Value,
    force: bool,
) -> Result<bool, String> {
    let js_vm = vm2_slot::json_bridge::from_serde(vm);
    if vm2_slot::kind::is_custom_kvm_mode(&js_vm, &vm2_slot::kind::ModeOpts::default(), env) {
        return Err("kvm_crag_license_custom_node_unsupported".to_owned());
    }
    let files = match license.kvm_license(vm) {
        Ok(Some(f)) => f,
        Ok(None) => return Ok(false),
        Err(e) => return Err(e.code),
    };
    let input = vm2_crag::js::stringify(&files);
    let digest = hex::encode(sha2::Sha256::digest(input.as_bytes()));
    let rt = vm.get("runtime");
    let key = vm2_crag::js::stringify(&serde_json::json!([
        project_root.to_string_lossy(),
        vm.get("node_id").cloned().unwrap_or(Value::Null),
        vm.get("id").cloned().unwrap_or(Value::Null),
        rt.and_then(|r| r.get("container_id"))
            .cloned()
            .unwrap_or(Value::Null),
        rt.and_then(|r| r.get("started_at"))
            .cloned()
            .unwrap_or(Value::Null),
    ]));
    // `publishing.get(key)`: a different payload in flight is an error; the same one is waited for.
    loop {
        {
            let mut st = state.inner.lock().unwrap_or_else(|p| p.into_inner());
            match st.active.get(&key) {
                Some(d) if *d != digest => return Err("crag_guest_license_changed".to_owned()),
                Some(_) => {}
                None => {
                    if !force && st.published.get(&key) == Some(&digest) {
                        return Ok(true);
                    }
                    st.published.remove(&key);
                    st.active.insert(key.clone(), digest.clone());
                    break;
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    struct Release<'s>(&'s NodeLicensePublishing, String);
    impl Drop for Release<'_> {
        fn drop(&mut self) {
            let mut st = self.0.inner.lock().unwrap_or_else(|p| p.into_inner());
            st.active.remove(&self.1);
        }
    }
    let _release = Release(state, key.clone());
    let script =
        std::fs::read_to_string(project_root.join("docker/kin-kvm/guest/kin-crag-license"))
            .map_err(|_| "crag_guest_license_sync_failed".to_owned())?;
    let r = guest
        .guest_python(vm, &script, &[], Some(&input), 4000)
        .await;
    if !r.ok {
        return Err("crag_guest_license_sync_failed".to_owned());
    }
    let mut st = state.inner.lock().unwrap_or_else(|p| p.into_inner());
    if st.published.insert(key.clone(), digest).is_none() {
        st.order.push_back(key);
    }
    if st.published.len() > 1024 {
        while let Some(old) = st.order.pop_front() {
            if st.published.remove(&old).is_some() {
                break;
            }
        }
    }
    Ok(true)
}

/// The node KVM publisher of the subscription host (`SlotSubscriptionHost::node_kvm`): admission,
/// roster and resync publish a node KVM slot's grant into its guest exactly like Node's
/// `publishKvmCragLicense(projectRoot, vm, { force })` (kvm-crag-license.mjs:39) — the guest
/// licence script through the node's Docker — instead of the Docker-only cluster file delivery,
/// which never has files for a KVM slot (`readCragClusterSubscription`) and so answered `false`
/// = `license_crag_host_usage_unverified` for every request. Shares [`NodeLicensePublishing`] with
/// the node boot so both see the same in-flight / published state.
pub struct NodeKvmLicensePublisher {
    pub project_root: PathBuf,
    pub env: SlotEnv,
    pub license: Arc<dyn vm2_crag::kvm::GuestFiles>,
    pub guest: Arc<dyn vm2_crag::kvm::GuestTransport>,
    pub state: Arc<NodeLicensePublishing>,
}

impl vm2_kernelops::subhost::ClusterPublisher for NodeKvmLicensePublisher {
    fn publish<'a>(
        &'a self,
        vm: &'a Value,
        force: bool,
    ) -> vm2_crag::subscription::BoxFut<'a, vm2_crag::CragResult<bool>> {
        Box::pin(async move {
            publish_node_kvm_license_with(
                &self.project_root,
                &self.env,
                self.license.as_ref(),
                self.guest.as_ref(),
                &self.state,
                vm,
                force,
            )
            .await
            .map_err(|code| vm2_crag::CragError::new(&code, 503))
        })
    }
}
