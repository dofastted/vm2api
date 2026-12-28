//! Boot and reload of a slot on a cluster node (`cluster/remote-slot.mjs` `startRemoteSlot`
//! :1945 / `startRemoteSlotAdmitted` :1953, `reloadRemoteSlot` :2155, `prepare` :1843,
//! `ensureNodeSlotImage` :1608, `ensureRemoteEgress` :968, `ensureRemoteNetwork` :545,
//! `resolveRemoteEgressPorts` :636, `probeRemoteAccel` :1225; `remote-slot-files.mjs`
//! `pushSlotFiles` / `pushSlotBinaries` / `pushSlotCredentials`; `slot-computer-files.mjs`).
//!
//! Hard rules kept here:
//! * the exit is never chosen here: the slot's own `vm.proxy` is used as bound (the exit
//!   controller ran before the boot); a blocked or missing proxy fails the boot;
//! * the old container is renamed aside (not removed) until its replacement is up, and rolled
//!   back in place on any failure (network endpoints included);
//! * "not found" is only an Engine 404 that names the object (X13: vm2-slot's Engine client);
//! * a migration boot runs on the exact pinned image id, refused when it is not on the node.
//!
//! What lives outside the cluster crate (routing, the local `vms/<id>/` writers, the slot
//! payload and CRAG package, the subscription files, the record) comes in through
//! [`NodeBootEnv`]. Golden: `node_boot.json` (Node's start / reload against the recording
//! fake ssh2 client and fake Docker daemon).
#![allow(clippy::result_large_err)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use vm2_slot::engine::resolve_kernel_dataplane;
use vm2_slot::env::SlotEnv;
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::kind::{ModeOpts, is_codex_vm, is_custom_kvm_mode, is_kvm_runtime};
use vm2_slot::naming::{
    LOCAL_EGRESS_ID, bridge_name, container_name, is_local_egress_proxy, network_name,
};

use crate::crag_publish::{Publications, SubscriptionFiles};
use crate::docker_ssh::SshDockerConnector;
use crate::error::{ClusterError, ClusterResult};
use crate::js::{to_js, to_serde};
use crate::node_files::{
    self as files, BinFile, Prepared, ShaMemo, accept_remote_native_claude_setup,
    migrate_claude_dir, push_crag_slot, push_kvm_kernel_selector, push_live_wrap,
    push_slot_credentials, remote_slot_path, slot_file_set,
};
use crate::node_host::NodeHost;
use crate::node_spec::*;
use crate::remote_fs::{
    NameRng, Owner, read_remote_file_no_follow, remote_file_sha256, run_remote, write_remote_file,
};
use crate::ssh::session::{SshSession, shell_quote};

use vm2_slot::docker_engine::{Engine, EngineError};

pub type NodeEngine = Engine<SshDockerConnector>;

fn eng(e: EngineError) -> ClusterError {
    ClusterError::new(e.status, e.code, e.message)
}

fn js_s(vm: &JsValue, k: &str) -> String {
    vm.get(k)
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string)
        .unwrap_or_default()
}

/// What a node boot reads from the rest of vm2d.
pub trait NodeBootEnv: Send + Sync {
    fn env(&self) -> &SlotEnv;
    /// The control plane's project root (`vms/<id>/` lives under it).
    fn project_root(&self) -> PathBuf;
    /// `resolveSlotRouting(projectRoot, routing)`.
    fn routing(&self) -> JsValue;
    /// `writeWorkerFiles(vm, projectRoot, { transparent: true, routing })`: write run/
    /// (kernel.json, worker.json, internal.token) for a baked-kernel node host; `Err` = Node's throw.
    /// `ipv6` is the pool switch this boot read ([`Self::ipv6_enabled`]).
    fn write_worker_files(&self, vm: &JsValue, ipv6: bool) -> Result<(), String>;
    /// `ensureGuestMachineIdFile(projectRoot, vm)`: `vms/<id>/machine-id` = the record's
    /// `fingerprint.guest_machine_id` (32 hex), rewritten only when it differs.
    fn ensure_machine_id(&self, vm: &JsValue) {
        let id = vm
            .get("fingerprint")
            .and_then(|f| f.get("guest_machine_id"))
            .map(JsValue::to_js_string)
            .unwrap_or_default();
        let id = id.trim();
        let vm_id = js_s(vm, "id");
        if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) || vm_id.is_empty() {
            return;
        }
        let dir = self.project_root().join("vms").join(&vm_id);
        let dest = dir.join("machine-id");
        if std::fs::read_to_string(&dest).is_ok_and(|c| c.trim().eq_ignore_ascii_case(id)) {
            return;
        }
        let _ = std::fs::create_dir_all(&dir);
        if std::fs::symlink_metadata(&dest).is_ok_and(|m| m.is_dir()) {
            let _ = std::fs::remove_dir_all(&dest);
        } else {
            let _ = std::fs::remove_file(&dest);
        }
        use std::os::unix::fs::OpenOptionsExt as _;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&dest)
        {
            let _ =
                std::io::Write::write_all(&mut f, format!("{}\n", id.to_lowercase()).as_bytes());
        }
    }
    /// The wrap payload of `pushLiveWrap(…, { required })` (kin-kernel wrapper + bin, cli-node,
    /// cc-node, glibc): `Ok(None)` = kernel missing and not required (skipped); `Err((code,
    /// message))` = `kernel_package_missing` when required (kernel or cli-node missing).
    fn live_wrap_files(&self, required: bool) -> Result<Option<Vec<BinFile>>, (String, String)>;
    /// `publishKvmCragLicense(projectRoot, vm, { force: true })` (vm2-crag, S8) before a running
    /// KVM CRAG slot's kernel restart on reload.
    fn publish_kvm_crag_license<'a>(
        &'a self,
        vm: &'a JsValue,
    ) -> crate::ssh::session::BoxFut<'a, Result<(), String>> {
        let _ = vm;
        Box::pin(async { Err("kvm_crag_license_unwired".to_string()) })
    }
    /// `cragSlotPayload(projectRoot, { required })` → files (rel under `opt/kin/` stripped) +
    /// digest; `Ok(None)` = no package and not required.
    fn crag_payload(&self, required: bool) -> ClusterResult<Option<(Vec<BinFile>, String)>>;
    /// Slot-aware variant of [`Self::crag_payload`] so per-slot custom-OS (`crag-debian13`) slots
    /// allow unbundled shared-store CRAG packages even without global `KIN_OS_RUNTIME_MODE`.
    fn crag_payload_for(
        &self,
        _vm: &JsValue,
        required: bool,
    ) -> ClusterResult<Option<(Vec<BinFile>, String)>> {
        self.crag_payload(required)
    }
    /// The binaries for slot-bin (missing = skipped): vm2d pushes `kin-egress` only (Node also
    /// `kin-worker`; vm2-hostports H-22).
    fn slot_binaries(&self) -> Vec<(String, Option<Vec<u8>>)>;
    /// `proxy_pool_config` (egress config input).
    fn pool_config(&self) -> Option<vm2_slot::jscompat_local::json::JsObject> {
        None
    }
    /// `proxy_pool_config.ipv6_enabled` as the pool holds it now. A boot reads it once, waiting
    /// for the pool as long as it takes: a guessed "off" would mark the slot as failed to start.
    fn ipv6_enabled(&self) -> crate::ssh::session::BoxFut<'_, bool> {
        Box::pin(async { false })
    }
    /// `readCragClusterSubscription(projectRoot, vm)`.
    fn subscription_files(&self, vm: &JsValue) -> Option<SubscriptionFiles> {
        let _ = vm;
        None
    }
    /// `projectCragUniversalVm(projectRoot, vm)` (CRAG dataplane slots before boot).
    fn project_crag_universal(&self, vm: &JsValue) {
        let _ = vm;
    }
    /// `localComputerFiles` + custom-user `runtime-etc` (only Docker, non-codex slots).
    fn computer_files(&self, vm: &JsValue) -> Option<Vec<(String, Vec<u8>)>> {
        let fp = self
            .project_root()
            .join("vms")
            .join(js_s(vm, "id"))
            .join("kvm")
            .join("fingerprint");
        files::local_computer_files(&fp)
    }
    /// Local KVM `fingerprint/` assets (`hardware.json`, `qemu-smbios.args`, `system/etc/*`,
    /// `10-slot-preset.json`) to upload before booting a remote KVM slot.
    fn kvm_fingerprint_files(&self, vm: &JsValue) -> Vec<(String, Vec<u8>)> {
        let fp = self
            .project_root()
            .join("vms")
            .join(js_s(vm, "id"))
            .join("kvm")
            .join("fingerprint");
        files::local_kvm_fingerprint_files(&fp)
    }
    /// Persist `vm.machine` (MAC / disk serial backfilled from an existing KVM container).
    fn persist_machine(&self, vm_id: &str, machine: &JsValue) {
        let _ = (vm_id, machine);
    }
    /// After a credential push: strip a local emailed credential and mirror presence into the record.
    fn after_credentials_push(&self, vm: &JsValue, emailed: bool) {
        let _ = (vm, emailed);
    }
    /// `Date.now()`.
    fn now_ms(&self) -> i64;
    /// `routing.vm.allow_tcg`.
    fn allow_tcg(&self) -> bool {
        false
    }
}

/// `slotHost(vm)` of a (Linux) cluster node as vm2-slot's kernel-config host shape: the kernel
/// and CLIs are baked into the slot image (`bakedKernel`), cli-node / cc-node at `/opt/kin-live`.
pub fn node_host_shape() -> vm2_slot::kernel_config::HostShape {
    vm2_slot::kernel_config::HostShape {
        native: false,
        baked_kernel: true,
        node_paths: None,
        bins: Some((
            concat!("/opt", "/kin-live", "/cli-node").to_string(),
            concat!("/opt", "/kin-live", "/cc-node").to_string(),
        )),
    }
}

/// The node-side session of one boot (`nodeSession(nodeId)` + the random-name source).
pub struct BootSession<'a> {
    pub ns: &'a crate::remote_slot::NodeSession,
    pub rng: &'a dyn NameRng,
}

impl BootSession<'_> {
    fn s(&self) -> &dyn SshSession {
        &*self.ns.conn.session
    }
    fn docker(&self) -> &NodeEngine {
        &self.ns.docker
    }
    fn host(&self) -> &NodeHost {
        &self.ns.host
    }
    fn node_id(&self) -> &str {
        &self.ns.node_id
    }
}

/// State kept across boots (`prepared`, `srcSha256`, CRAG publications).
pub struct BootState {
    pub prepared: Prepared,
    pub sha: ShaMemo,
    pub publications: Arc<Publications>,
}

impl Default for BootState {
    fn default() -> Self {
        Self {
            prepared: Prepared::default(),
            sha: ShaMemo::default(),
            publications: Publications::new(),
        }
    }
}

/// Images the boot needs: the spec reference and the build job (`slotImageSpec` /
/// `startSlotImageBuild` + `awaitSlotImageBuild`; [`crate::node_images::SlotImageJobs`]).
pub trait ImageSource: Send + Sync {
    fn reference(&self, kernel: &str, runtime: &str) -> ClusterResult<String>;
    fn build<'a>(
        &'a self,
        node_id: &'a str,
        kernel: &'a str,
        runtime: &'a str,
    ) -> crate::ssh::session::BoxFut<'a, crate::node_images::ImageJob>;
}

/// [`ImageSource`] over the node image build jobs.
pub struct JobsImageSource(pub Arc<crate::node_images::SlotImageJobs>);

impl ImageSource for JobsImageSource {
    fn reference(&self, kernel: &str, runtime: &str) -> ClusterResult<String> {
        Ok(self.0.spec(kernel, runtime)?.reference)
    }
    fn build<'a>(
        &'a self,
        node_id: &'a str,
        kernel: &'a str,
        runtime: &'a str,
    ) -> crate::ssh::session::BoxFut<'a, crate::node_images::ImageJob> {
        Box::pin(async move {
            match self.0.start(node_id, kernel, runtime) {
                Ok(h) => h.wait().await,
                Err(e) => crate::node_images::ImageJob {
                    status: "failed".into(),
                    reference: String::new(),
                    kernel: kernel.into(),
                    log: e.message,
                    started_at: String::new(),
                    finished_at: None,
                },
            }
        })
    }
}

/// `ensureNodeSlotImage(session, nodeId, projectRoot, kernel, runtime)`.
pub async fn ensure_node_slot_image(
    bs: &BootSession<'_>,
    images: &dyn ImageSource,
    kernel: &str,
    runtime: &str,
) -> Result<String, BootResult> {
    let r = images
        .reference(kernel, runtime)
        .map_err(|e| BootResult::from_err(&e))?;
    let present = |r: String| async move {
        crate::node_images::image_present(bs.docker(), &r)
            .await
            .map_err(|e| BootResult::from_err(&e))
    };
    if present(r.clone()).await? {
        return Ok(r);
    }
    let job = images.build(bs.node_id(), kernel, runtime).await;
    if job.status != "done" || !present(r.clone()).await? {
        let last = crate::ssh::text::js_trim(&job.log)
            .split('\n')
            .next_back()
            .unwrap_or("")
            .to_string();
        return Err(BootResult::fail(
            "slot_image_build_failed",
            format!("节点 {} 构建槽位镜像 {r} 失败：{last}", bs.node_id()),
        ));
    }
    Ok(r)
}

/// Relays to the slot's kernel and worker sockets (`clusterManager().ensureSlotRelays`).
pub trait RelayPort: Send + Sync {
    fn ensure<'a>(
        &'a self,
        node_id: &'a str,
        vm_id: &'a str,
    ) -> crate::ssh::session::BoxFut<'a, ClusterResult<(String, String)>>;
}

/// `{ ok, action, runtime }` / `{ ok: false, code, error }`.
#[derive(Clone, Debug, PartialEq)]
pub struct BootResult {
    pub ok: bool,
    pub action: String,
    pub code: Option<String>,
    pub error: Option<String>,
    /// The rebuilt `vm.runtime` (also applied to the vm passed in).
    pub runtime: Option<Value>,
}

impl BootResult {
    fn fail(code: &str, error: impl Into<String>) -> Self {
        Self {
            ok: false,
            action: String::new(),
            code: Some(code.into()),
            error: Some(error.into()),
            runtime: None,
        }
    }
    fn from_err(e: &ClusterError) -> Self {
        Self::fail(&e.code, e.message.clone())
    }
    pub fn to_json(&self) -> Value {
        if self.ok {
            json!({"ok": true, "action": self.action, "runtime": self.runtime})
        } else {
            json!({"ok": false, "code": self.code, "error": self.error})
        }
    }
}

/// `remoteSlotOwner(host, vm)` as an `Owner` (root SSH: 10000+n; else the SSH user).
pub fn slot_owner(host: &NodeHost, vm: &JsValue, env: &SlotEnv) -> Owner {
    let o = vm2_slot::owner::slot_runtime_owner(vm, env);
    let (uid, gid) = crate::manager::remote_slot_owner(host, (o.uid as u32, o.gid as u32));
    Owner { uid, gid }
}

fn owner_for(host: &NodeHost, vm: &JsValue, env: &SlotEnv) -> Option<Owner> {
    (host.uid == 0).then(|| slot_owner(host, vm, env))
}

/// `probeRemoteAccel(session, routing)`.
pub async fn probe_remote_accel(s: &dyn SshSession, allow_tcg: bool) -> Result<String, String> {
    match run_remote(
        s,
        "test -c /dev/kvm && test -r /dev/kvm && test -w /dev/kvm",
        Some(Duration::from_millis(8_000)),
        None,
    )
    .await
    {
        Ok(_) => Ok("kvm".into()),
        Err(_) if allow_tcg => Ok("tcg".into()),
        Err(_) => Err("节点没有 /dev/kvm，且未允许 TCG".into()),
    }
}

/// `ensureRemoteNetwork(docker, { name, bridge, masquerade, labels, runIp, prefix })` →
/// `(name, subnet, gateway, bridge)`.
pub async fn ensure_remote_network(
    bs: &BootSession<'_>,
    name: &str,
    bridge: &str,
    masquerade: bool,
    labels: Value,
    prefix: Option<u32>,
    pool_config: Option<&vm2_slot::jscompat_local::json::JsObject>,
) -> ClusterResult<(String, String, String, String)> {
    let mut info = bs
        .docker()
        .inspect_network(name)
        .await
        .map_err(eng)?
        .map(|v| to_serde(&v));
    if info.is_none() {
        // No conflict data means no safe explicit choice: let the daemon pool decide.
        let ipam = match bs.docker().list_networks().await {
            Ok(nets) => {
                let nets: Vec<Value> = nets.iter().map(to_serde).collect();
                let routes = run_remote(bs.s(), "ip route", None, None)
                    .await
                    .unwrap_or_default();
                Some(
                    remote_egress_ipam(name, &nets, &routes, pool_config, prefix)
                        .map_err(|c| ClusterError::new(502, &c, c.clone()))?,
                )
            }
            Err(_) => None,
        };
        let body = network_create_body(name, bridge, masquerade, &labels, ipam.as_ref());
        bs.docker()
            .create_network(&to_js(&body))
            .await
            .map_err(eng)?;
        info = bs
            .docker()
            .inspect_network(name)
            .await
            .map_err(eng)?
            .map(|v| to_serde(&v));
    }
    let Some((subnet, gateway)) = info.as_ref().and_then(ipv4_config_of) else {
        return Err(ClusterError::new(
            502,
            "egress_network_failed",
            format!("egress network {name} has no subnet"),
        ));
    };
    Ok((name.into(), subnet, gateway, bridge.into()))
}

/// `resolveRemoteEgressPorts(session, vmId, dir)` → `(tcp, dns)`.
pub async fn resolve_remote_egress_ports(
    s: &dyn SshSession,
    root: &str,
    vm_id: &str,
    dir: &str,
) -> ClusterResult<(u32, u32)> {
    if let Ok(Some(body)) = read_remote_file_no_follow(s, &format!("{dir}/egress.json"), None).await
    {
        if let Ok(cfg) = serde_json::from_slice::<Value>(&body) {
            let p = |k: &str| {
                vm2_slot::egress::helper::port_from_listen_spec(
                    cfg.get(k).map(crate::js::to_js).as_ref(),
                )
            };
            let (t, d) = (p("listen_tcp"), p("listen_dns"));
            if t > 0 && d > 0 {
                return Ok((t, d));
            }
        }
    }
    let out = run_remote(s, &allocated_ports_script(root), None, None)
        .await
        .unwrap_or_default();
    let used: std::collections::BTreeSet<u32> = out
        .split('\n')
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .filter(|p| *p > 0 && *p < 65536)
        .collect();
    let pair = if used.is_empty() {
        vm2_slot::naming::ports_for_proxy(vm_id)
    } else {
        vm2_slot::naming::ports_for_proxy_probing(
            vm_id,
            |p| used.contains(&p.tcp) || used.contains(&p.dns),
            u32::MAX,
        )
        .ok_or_else(|| {
            ClusterError::new(
                502,
                "egress_ports_exhausted",
                "egress_ports_exhausted: no free pair in 8000 slots from 20000",
            )
        })?
    };
    Ok((pair.tcp, pair.dns))
}

/// `ensureRemoteEgress(session, vm, { imageRef, binaryDigest, projectRoot })` result.
#[derive(Clone, Debug, PartialEq)]
pub struct Egress {
    pub mode: String,
    pub network: String,
    pub egress: Option<String>,
    pub ip: String,
}

/// The pool's IPv6 switch for one boot; only a slot bound to an IPv6 proxy depends on it.
async fn boot_ipv6(env: &dyn NodeBootEnv, vm: &JsValue) -> bool {
    vm2_slot::socks::proxy_blocked_reason(vm.get("proxy"), false).is_some()
        && env.ipv6_enabled().await
}

/// `ensureRemoteEgress` (per-VM SOCKS exit or the node's local masquerading bridge). The
/// shared-helper mode (`runtime.egress_mode === 'shared'`) is not supported on nodes here
/// (S10-15): it is refused instead of falling back to a per-VM bridge.
pub async fn ensure_remote_egress(
    bs: &BootSession<'_>,
    env: &dyn NodeBootEnv,
    vm: &JsValue,
    image_ref: &str,
    binary_digest: &str,
    ipv6: bool,
) -> Result<Egress, BootResult> {
    let proxy = vm.get("proxy");
    if let Some(b) = vm2_slot::socks::proxy_blocked_reason(proxy, ipv6) {
        return Err(BootResult::fail(b, b));
    }
    if vm2_slot::naming::is_shared_mode_vm(vm) && !is_local_egress_proxy(proxy) {
        return Err(BootResult::fail(
            "shared_egress_unsupported",
            "节点共享出口暂不支持（S10-15）",
        ));
    }
    let pool = env.pool_config();
    let net_err = |e: ClusterError| BootResult::from_err(&e);
    if is_local_egress_proxy(proxy) {
        let id = proxy
            .and_then(|p| p.get("id"))
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string)
            .unwrap_or_else(|| LOCAL_EGRESS_ID.to_string());
        let (name, ..) = ensure_remote_network(
            bs,
            &network_name(&id),
            &bridge_name(&id),
            true,
            json!({}),
            None,
            pool.as_ref(),
        )
        .await
        .map_err(net_err)?;
        return Ok(Egress {
            mode: "local".into(),
            network: name,
            egress: None,
            ip: String::new(),
        });
    }
    let proxy_id = proxy
        .and_then(|p| p.get("id"))
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string);
    let proxy_url = vm2_slot::socks::bound_proxy_url(proxy, ipv6).unwrap_or_default();
    let (Some(proxy_id), false) = (proxy_id, proxy_url.is_empty()) else {
        return Err(BootResult::fail(
            "proxy_required",
            "bound SOCKS5 id and url required; refusing fallback",
        ));
    };
    if bs.host().uid != 0 && !bs.host().sudo {
        return Err(BootResult::fail(
            "egress_sudo_required",
            "节点需要 root 或免密 sudo 才能为 SOCKS5 出口写 iptables",
        ));
    }
    let id = js_s(vm, "id");
    let names = slot_egress_names(&id);
    let slot_dir = crate::manager::remote_slot_dir(bs.host(), &id);
    let dir = format!("{slot_dir}/egress");
    let (tcp, dns) = resolve_remote_egress_ports(bs.s(), &bs.host().root, &id, &dir)
        .await
        .map_err(net_err)?;
    let slot_bin = shell_quote(&format!("{slot_dir}/slot-bin"));
    run_remote(
        bs.s(),
        &format!("umask 077 && mkdir -p {slot_bin} && chmod 755 {slot_bin}"),
        None,
        None,
    )
    .await
    .map_err(net_err)?;
    let (net_name, subnet, gateway, bridge) = ensure_remote_network(
        bs,
        &names.network,
        &names.bridge,
        false,
        json!({"kin.egress.vm": id}),
        None,
        pool.as_ref(),
    )
    .await
    .map_err(net_err)?;
    let empty_types = vm2_slot::egress::config::proxy_dns_empty_types(proxy);
    let dns_upstream = vm2_slot::egress::ops::configured_dns_upstream(pool.as_ref());
    let cfg =
        vm2_slot::egress::config::egress_config_for(&vm2_slot::egress::config::EgressConfigInput {
            proxy_id: &proxy_id,
            proxy_url: &proxy_url,
            listen_tcp: &format!("{gateway}:{tcp}"),
            listen_dns: &format!("{gateway}:{dns}"),
            dns_upstream: Some(&dns_upstream),
            dns_empty_types: empty_types,
            domain_forward: proxy.and_then(|p| p.get("domain_forward"))
                == Some(&JsValue::Bool(true)),
            routes: Vec::new(),
            pool_config: pool.as_ref(),
            proxy,
            internal_probe_env: false,
        });
    let body = vm2_slot::egress::config::egress_config_body(&cfg);
    let (digest, spec) = remote_egress_container(
        &id,
        &proxy_id,
        &dir,
        image_ref,
        &body,
        bs.host().uid,
        bs.host().gid,
        binary_digest,
    );
    let existing = bs
        .docker()
        .inspect_container(&names.egress)
        .await
        .map_err(|e| net_err(eng(e)))?
        .map(|v| to_serde(&v));
    let cfg_file = format!("{dir}/egress.json");
    let mut reuse = can_reuse_remote_egress(existing.as_ref(), &digest)
        && can_reload_remote_egress(existing.as_ref());
    let rng = bs.rng;
    if reuse {
        match read_remote_file_no_follow(bs.s(), &cfg_file, None)
            .await
            .ok()
            .flatten()
        {
            None => reuse = false,
            Some(cur) if cur != body.as_bytes() => {
                let sftp = crate::gate::open_sftp(bs.s()).await.map_err(net_err)?;
                write_remote_file(&*sftp, rng, &cfg_file, body.as_bytes(), 0o600, None, None)
                    .await
                    .map_err(net_err)?;
                bs.docker()
                    .kill(&names.egress, "HUP")
                    .await
                    .map_err(|e| net_err(eng(e)))?;
            }
            Some(_) => {}
        }
    }
    if !reuse {
        run_remote(
            bs.s(),
            &format!(
                "umask 077 && mkdir -p {} && chmod 700 {}",
                shell_quote(&dir),
                shell_quote(&dir)
            ),
            None,
            None,
        )
        .await
        .map_err(net_err)?;
        let sftp = crate::gate::open_sftp(bs.s()).await.map_err(net_err)?;
        write_remote_file(&*sftp, rng, &cfg_file, body.as_bytes(), 0o600, None, None)
            .await
            .map_err(net_err)?;
        if existing.is_some() {
            bs.docker()
                .remove_container(&names.egress, true, true)
                .await
                .map_err(|e| net_err(eng(e)))?;
        }
        bs.docker()
            .create_container(&names.egress, &to_js(&spec))
            .await
            .map_err(|e| net_err(eng(e)))?;
        bs.docker()
            .container_action(&names.egress, "start", None)
            .await
            .map_err(|e| net_err(eng(e)))?;
    }
    run_remote(
        bs.s(),
        &format!(
            "bash -c {}",
            shell_quote(&egress_listen_probe(&gateway, tcp))
        ),
        Some(Duration::from_millis(20_000)),
        Some("egress_not_listening"),
    )
    .await
    .map_err(net_err)?;
    let plan = vm2_slot::egress::iptables::iptables_plan(&vm2_slot::egress::iptables::PlanInput {
        chain: &names.chain,
        bridge: &bridge,
        subnet: &subnet,
        tcp_port: tcp,
        dns_port: dns,
    });
    run_remote(
        bs.s(),
        &remote_iptables_script(&plan.add, bs.host().uid != 0),
        None,
        Some("egress_iptables_failed"),
    )
    .await
    .map_err(net_err)?;
    Ok(Egress {
        mode: "socks".into(),
        network: net_name,
        egress: Some(names.egress),
        ip: String::new(),
    })
}

pub fn vm_slot_generation(vm: &JsValue) -> Option<String> {
    let g = js_s(vm, "slot_generation");
    if !g.trim().is_empty() {
        return Some(g.trim().to_owned());
    }
    let c = js_s(vm, "created_at");
    if !c.trim().is_empty() {
        return Some(c.trim().to_owned());
    }
    None
}

// A cold connection can also encounter an empty directory left by an older
// deployment, before remote retirement fences existed.
fn current_slot_generation(
    root: &std::path::Path,
    id: &str,
    vm: &JsValue,
) -> ClusterResult<Option<String>> {
    let store = vm2_slot::vm_file::VmStore::new(
        root.to_string_lossy(),
        Arc::new(vm2_slot::util::SystemClock),
    );
    let expected = vm_slot_generation(vm);
    let live = store
        .read(id)
        .map_err(|_| ClusterError::new(502, "slot_record_read_failed", "无法校验槽位记录"))?;
    if live.is_none_or(|record| vm_slot_generation(&JsValue::Object(record)) != expected) {
        return Err(ClusterError::new(
            409,
            "remote_dir_generation_mismatch",
            "槽位已删除或重建，拒绝使用过期记录初始化远端目录",
        ));
    }
    Ok(expected)
}

/// Node slots are linux/amd64 (`preflight::AMD64`), but a control plane on arm64 has aarch64
/// programs next to it, which a node could not run.
fn require_amd64_binaries(binaries: &[(String, Option<Vec<u8>>)]) -> ClusterResult<()> {
    for (name, data) in binaries {
        let Some(data) = data else { continue };
        // ELF, 64-bit, little-endian, `e_machine` 62 (x86-64).
        let amd64 =
            data.len() >= 64 && data.starts_with(b"\x7fELF\x02\x01") && data[18..20] == [62, 0];
        if !amd64 {
            return Err(ClusterError::new(
                500,
                "slot_payload_invalid",
                format!("{name} 不是 linux amd64 ELF，未推送到节点"),
            ));
        }
    }
    Ok(())
}

/// `pushSlotBinaries(vm, projectRoot, session)` → binary digest.
pub async fn push_slot_binaries(
    bs: &BootSession<'_>,
    st: &BootState,
    env: &dyn NodeBootEnv,
    vm: &JsValue,
) -> ClusterResult<String> {
    // Before anything is written on the node.
    let binaries = env.slot_binaries();
    require_amd64_binaries(&binaries)?;
    let id = js_s(vm, "id");
    let dir = crate::manager::remote_slot_dir(bs.host(), &id);
    let owner = owner_for(bs.host(), vm, env.env());
    let slot_gen = current_slot_generation(&env.project_root(), &id, vm)?;
    st.prepared
        .ensure(bs.s(), &dir, &id, owner, slot_gen.as_deref())
        .await?;
    let remote = format!("{dir}/slot-bin");
    let mut digest = <sha2::Sha256 as sha2::Digest>::new();
    for (name, data) in binaries {
        let Some(data) = data else { continue };
        let target = format!("{remote}/{name}");
        let sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&data));
        if remote_file_sha256(bs.s(), &target).await?.as_deref() != Some(sha.as_str()) {
            let sftp = crate::gate::open_sftp(bs.s()).await?;
            write_remote_file(&*sftp, bs.rng, &target, &data, 0o755, owner, None).await?;
        }
        sha2::Digest::update(&mut digest, name.as_bytes());
        sha2::Digest::update(&mut digest, &data);
    }
    // Node ignores the result here (not required: only a missing kernel, which is skipped).
    let _ = push_live_wrap(
        bs.s(),
        bs.rng,
        &st.sha,
        &dir,
        &bs.host().root,
        owner,
        env.live_wrap_files(false),
        false,
    )
    .await?;
    let required = is_kvm_runtime(vm) && !is_codex_vm(vm);
    let payload = env.crag_payload_for(vm, required)?;
    push_crag_slot(
        bs.s(),
        bs.rng,
        &st.sha,
        &dir,
        &bs.host().root,
        owner,
        payload,
        vm2_slot::spec::SeccompProfile::CragV2.text().as_bytes(),
    )
    .await?;
    Ok(hex::encode(sha2::Digest::finalize(digest)))
}

/// What the auth CLI push of a remote slot came to (failures are a [`ClusterError`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthCragPush {
    Pushed,
    /// The control plane has no CRAG package for this architecture.
    PackageMissing {
        arch: &'static str,
    },
    /// The slot serves inference from the same tree, so a login must not replace it.
    ActiveCrag,
    /// Not a slot this push applies to (Codex, or no node runtime).
    Unsupported,
}

/// The payload of an auth CLI push, or why nothing may be pushed. Reads the control plane only.
pub fn auth_crag_payload(
    env: &dyn NodeBootEnv,
    vm: &JsValue,
) -> ClusterResult<Result<(Vec<BinFile>, String), AuthCragPush>> {
    if is_codex_vm(vm) {
        return Ok(Err(AuthCragPush::Unsupported));
    }
    if vm2_slot::engine::is_active_crag_slot(vm, &env.routing()) {
        return Ok(Err(AuthCragPush::ActiveCrag));
    }
    Ok(env
        .crag_payload_for(vm, false)?
        .ok_or_else(|| AuthCragPush::PackageMissing {
            arch: vm2_slot::kernel_config::slot_crag_arch(vm, env.env(), "amd64"),
        }))
}

/// Zero-restart push of the verified CRAG v2 tree ([`auth_crag_payload`]) onto a running remote
/// slot's `slot-bin` mount (`/opt/kin-live/crag-v2`) so Claude Code auth login can self-heal when
/// the bundled native Claude binary is missing or stale.
pub async fn push_auth_crag_slot(
    bs: &BootSession<'_>,
    st: &BootState,
    env: &dyn NodeBootEnv,
    vm: &JsValue,
    payload: (Vec<BinFile>, String),
) -> ClusterResult<()> {
    let id = js_s(vm, "id");
    if id.is_empty() {
        return Err(ClusterError::new(400, "vm_required", "vm id missing"));
    }
    let dir = crate::manager::remote_slot_dir(bs.host(), &id);
    let owner = owner_for(bs.host(), vm, env.env());
    let slot_gen = current_slot_generation(&env.project_root(), &id, vm)?;
    st.prepared
        .ensure(bs.s(), &dir, &id, owner, slot_gen.as_deref())
        .await?;
    push_crag_slot(
        bs.s(),
        bs.rng,
        &st.sha,
        &dir,
        &bs.host().root,
        owner,
        Some(payload),
        vm2_slot::spec::SeccompProfile::CragV2.text().as_bytes(),
    )
    .await
    .map(|_| ())
}

/// `pushSlotFiles(vm, slotDir, sets, session)` → pushed rels.
pub async fn push_slot_files(
    bs: &BootSession<'_>,
    st: &BootState,
    env: &dyn NodeBootEnv,
    vm: &JsValue,
    sets: &[&str],
) -> ClusterResult<Vec<String>> {
    let id = js_s(vm, "id");
    let dir = crate::manager::remote_slot_dir(bs.host(), &id);
    let owner = owner_for(bs.host(), vm, env.env());
    let slot_gen = current_slot_generation(&env.project_root(), &id, vm)?;
    st.prepared
        .ensure(bs.s(), &dir, &id, owner, slot_gen.as_deref())
        .await?;
    let local = env.project_root().join("vms").join(&id);
    let mut pushed = Vec::new();
    for rel in sets.iter().flat_map(|s| slot_file_set(s)) {
        let Ok(data) = std::fs::read(local.join(rel)) else {
            continue;
        };
        let config = (rel == "run/kernel.json")
            .then(|| serde_json::from_slice::<Value>(&data).ok())
            .flatten();
        if let Some(cfg) = &config {
            // Publish the payload (wrap kernel and, for CRAG, its package) before the config naming it.
            let crag = cfg.get("dataplane").and_then(Value::as_str) == Some("crag");
            if !is_codex_vm(vm) {
                let wrap = push_live_wrap(
                    bs.s(),
                    bs.rng,
                    &st.sha,
                    &dir,
                    &bs.host().root,
                    owner,
                    env.live_wrap_files(!crag),
                    true,
                )
                .await?;
                if let Err((code, msg)) = wrap {
                    return Err(ClusterError::new(
                        409,
                        &code,
                        format!("{msg}，未发布 kernel.json"),
                    ));
                }
                if crag {
                    let payload = env.crag_payload_for(vm, true)?;
                    push_crag_slot(
                        bs.s(),
                        bs.rng,
                        &st.sha,
                        &dir,
                        &bs.host().root,
                        owner,
                        payload,
                        vm2_slot::spec::SeccompProfile::CragV2.text().as_bytes(),
                    )
                    .await?;
                }
            }
            if crag && !is_codex_vm(vm) {
                let wd = cfg
                    .get("work_dir")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("/run/kin/work");
                accept_remote_native_claude_setup(bs.s(), bs.rng, &dir, owner, wd).await?;
            }
        }
        let sftp = crate::gate::open_sftp(bs.s()).await?;
        write_remote_file(
            &*sftp,
            bs.rng,
            &format!("{dir}/{}", remote_slot_path(rel)),
            &data,
            files::REMOTE_FILE_MODE,
            owner,
            None,
        )
        .await?;
        if rel == "run/kernel.json" && is_kvm_runtime(vm) && !is_codex_vm(vm) {
            let crag = config
                .as_ref()
                .and_then(|c| c.get("dataplane"))
                .and_then(Value::as_str)
                == Some("crag");
            push_kvm_kernel_selector(
                bs.s(),
                bs.rng,
                &dir,
                owner,
                if crag { "crag" } else { "cli-node" },
            )
            .await?;
        }
        pushed.push(rel.to_string());
    }
    Ok(pushed)
}

/// `reconcileSlotCredentials` = `pushSlotCredentials`.
pub async fn reconcile_slot_credentials(
    bs: &BootSession<'_>,
    st: &BootState,
    env: &dyn NodeBootEnv,
    vm: &JsValue,
) -> ClusterResult<bool> {
    let id = js_s(vm, "id");
    let dir = crate::manager::remote_slot_dir(bs.host(), &id);
    let owner = owner_for(bs.host(), vm, env.env());
    let slot_gen = current_slot_generation(&env.project_root(), &id, vm)?;
    st.prepared
        .ensure(bs.s(), &dir, &id, owner, slot_gen.as_deref())
        .await?;
    let local = env.project_root().join("vms").join(&id);
    let (pushed, emailed) =
        push_slot_credentials(bs.s(), bs.rng, &local, &dir, owner, is_codex_vm(vm)).await?;
    if pushed {
        env.after_credentials_push(vm, emailed);
    }
    Ok(pushed)
}

/// `clusterComputerPolicy(projectRoot, vm)` → `(computer, required)`.
pub fn cluster_computer_policy(env: &dyn NodeBootEnv, vm: &JsValue) -> (bool, bool) {
    let computer = !is_kvm_runtime(vm) && !is_codex_vm(vm) && env.computer_files(vm).is_some();
    let required = computer && vm2_slot::kernel_config::slot_telemetry_enabled(vm);
    (computer, required)
}

async fn publish_subscription(
    bs: &BootSession<'_>,
    st: &BootState,
    env: &dyn NodeBootEnv,
    vm: &JsValue,
    force: bool,
) -> ClusterResult<bool> {
    let pubs = &st.publications;
    let id = js_s(vm, "id");
    let root = crate::manager::remote_slot_dir(bs.host(), &id);
    let files = env.subscription_files(vm);
    pubs.publish(
        bs.s(),
        bs.rng,
        &root,
        owner_for(bs.host(), vm, env.env()),
        files.as_ref(),
        force,
    )
    .await
}

fn stamped_vm(vm: &JsValue) -> JsValue {
    let mut v = vm.clone();
    if let JsValue::Object(o) = &mut v {
        let kernel = match o.get("kernel") {
            Some(k) if k.truthy() && vm2_slot::naming::os_spec(&k.to_js_string()).is_some() => {
                k.clone()
            }
            _ => JsValue::from("ubuntu-24.04"),
        };
        o.set("kernel", kernel);
        let tz = vm2_slot::machine_profile::valid_timezone(&js_s(
            &JsValue::Object(o.clone()),
            "timezone",
        ));
        o.set(
            "timezone",
            if tz.is_empty() {
                "America/Los_Angeles".to_string()
            } else {
                tz
            },
        );
        if !o.get("locale").is_some_and(JsValue::truthy) {
            o.set("locale", vm2_slot::spec::STANDARD_LOCALE);
        }
    }
    v
}

/// The renamed-aside original: name, was running, network endpoints to restore.
type Backup = (String, bool, Vec<(String, Value)>);

/// Options of one start.
#[derive(Clone, Debug, Default)]
pub struct StartArgs {
    pub recreate: bool,
    /// A cold migration boots this exact image id.
    pub pinned_image_id: Option<String>,
}

/// `startRemoteSlotAdmitted(vm, projectRoot, { recreate, routing, pinnedImageId })`. `vm` is
/// updated in place (kernel / timezone / locale defaults, `machine` backfill, `runtime`).
#[allow(clippy::too_many_arguments)]
pub async fn start_remote_slot(
    bs: &BootSession<'_>,
    st: &BootState,
    env: &dyn NodeBootEnv,
    images: &dyn ImageSource,
    relays: &dyn RelayPort,
    vm: &mut JsValue,
    args: &StartArgs,
) -> BootResult {
    start_with_ipv6(bs, st, env, images, relays, vm, args, None).await
}

/// [`start_remote_slot`]; `ipv6` is the switch when a reload has already read it.
#[allow(clippy::too_many_arguments)]
async fn start_with_ipv6(
    bs: &BootSession<'_>,
    st: &BootState,
    env: &dyn NodeBootEnv,
    images: &dyn ImageSource,
    relays: &dyn RelayPort,
    vm: &mut JsValue,
    args: &StartArgs,
    ipv6: Option<bool>,
) -> BootResult {
    let mut backup: Option<Backup> = None;
    let r = start_inner(bs, st, env, images, relays, vm, args, ipv6, &mut backup).await;
    match r {
        Ok(b) => b,
        Err(e) => {
            if let Some((name, was_running, endpoints)) = backup {
                let slot = container_name(&js_s(vm, "id"));
                if let Ok(Some(left)) = bs.docker().inspect_container(&slot).await {
                    let id = left
                        .get("Id")
                        .map(JsValue::to_js_string)
                        .unwrap_or_default();
                    let _ = bs.docker().remove_container(&id, true, true).await;
                }
                if let Ok(Some(b)) = bs.docker().inspect_container(&name).await {
                    let id = b.get("Id").map(JsValue::to_js_string).unwrap_or_default();
                    let _ = bs.docker().rename_container(&id, &slot).await;
                    for (net, ep) in endpoints {
                        let _ = bs.docker().connect_network(&net, &slot, &to_js(&ep)).await;
                    }
                    if was_running {
                        let _ = bs.docker().container_action(&slot, "start", None).await;
                    }
                }
            }
            e
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn start_inner(
    bs: &BootSession<'_>,
    st: &BootState,
    env: &dyn NodeBootEnv,
    images: &dyn ImageSource,
    relays: &dyn RelayPort,
    vm: &mut JsValue,
    args: &StartArgs,
    ipv6: Option<bool>,
    backup: &mut Option<Backup>,
) -> Result<BootResult, BootResult> {
    let fail = |e: ClusterError| BootResult::from_err(&e);
    let kvm = is_kvm_runtime(vm);
    if !kvm && vm2_slot::capacity::slot_docker_cpus(vm).is_err() {
        return Err(BootResult::fail(
            "invalid_machine",
            "docker_cpus must be 0 (unlimited) or a number from 0.01 to 16",
        ));
    }
    *vm = stamped_vm(vm);
    let routing = env.routing();
    let id = js_s(vm, "id");
    let kernel = js_s(vm, "kernel");
    // prepare(): image (pinned for a migration), the KVM egress image, owner, dirs.
    let image = match &args.pinned_image_id {
        Some(pin) => {
            let ok = pin.len() == 71
                && pin.starts_with("sha256:")
                && pin[7..]
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            let present = ok
                && crate::node_images::image_present(bs.docker(), pin)
                    .await
                    .map_err(fail)?;
            if !present {
                return Ok(BootResult::fail(
                    "migration_image_missing",
                    "迁移锁定的原始镜像不存在",
                ));
            }
            pin.clone()
        }
        None => {
            match ensure_node_slot_image(bs, images, &kernel, if kvm { "kvm" } else { "docker" })
                .await
            {
                Ok(r) => r,
                Err(r) => return Ok(r),
            }
        }
    };
    // Egress helper runs kin-egress at /usr/local/bin; KVM images bake the payload under /opt/kin-guest.
    let egress_image = if kvm {
        match ensure_node_slot_image(bs, images, &kernel, "docker").await {
            Ok(r) => r,
            Err(r) => return Ok(r),
        }
    } else {
        image.clone()
    };
    let owner = slot_owner(bs.host(), vm, env.env());
    let user = format!("{}:{}", owner.uid, owner.gid);
    let remote_dir = crate::manager::remote_slot_dir(bs.host(), &id);
    let slot_dir = env
        .project_root()
        .join("vms")
        .join(&id)
        .to_string_lossy()
        .to_string();
    if resolve_kernel_dataplane(vm, &routing) == Some("crag") {
        env.project_crag_universal(vm);
    }
    let crag = !kvm && resolve_kernel_dataplane(vm, &routing) == Some("crag");
    let subscription = crag && env.subscription_files(vm).is_some();
    let (computer_on, computer_required) = cluster_computer_policy(env, vm);
    let mut accel = vm
        .get("runtime")
        .and_then(|r| r.get("accel"))
        .map(JsValue::to_js_string)
        .unwrap_or_default();
    if kvm && accel != "kvm" && accel != "tcg" {
        match probe_remote_accel(bs.s(), env.allow_tcg()).await {
            Ok(a) => accel = a,
            Err(e) => return Ok(BootResult::fail("kvm_unavailable", e)),
        }
    }
    let digest = push_slot_binaries(bs, st, env, vm).await.map_err(fail)?;
    let ipv6 = match ipv6 {
        Some(v) => v,
        None => boot_ipv6(env, vm).await,
    };
    let eg = match ensure_remote_egress(bs, env, vm, &egress_image, &digest, ipv6).await {
        Ok(e) => e,
        Err(r) => return Ok(r),
    };
    let name = container_name(&id);
    let relay = relays.ensure(bs.node_id(), &id).await.map_err(fail)?;
    let mut existing = bs
        .docker()
        .inspect_container(&name)
        .await
        .map_err(|e| fail(eng(e)))?
        .map(|v| to_serde(&v));
    if kvm {
        if let Some(ex) = &existing {
            backfill_machine(env, vm, ex);
        }
    }
    let env_ref = env.env();
    let matches = existing.as_ref().is_some_and(|ex| {
        ex.pointer("/Config/Image").and_then(Value::as_str) == Some(image.as_str())
            && ex
                .pointer("/HostConfig/NetworkMode")
                .and_then(Value::as_str)
                == Some(eg.network.as_str())
            && ex
                .pointer("/Config/Labels/kin.vm.layout")
                .and_then(Value::as_str)
                == Some(SLOT_LAYOUT)
            && runtime_label_of(ex) == vm2_slot::kind::runtime_kind(vm).as_str()
            && codex_role_matches(ex, vm)
            && cluster_docker_command_ready(vm, ex, &routing, env_ref)
            && (!subscription || has_cluster_subscription_binds_info(ex, &remote_dir))
            && (!computer_required || has_cluster_computer_binds(ex, &remote_dir))
            && ex.pointer("/State/Restarting") != Some(&Value::Bool(true))
            && !args.recreate
    });
    if matches {
        let ex = existing.as_ref().unwrap();
        update_restart_policy(bs.docker(), ex, remote_slot_restart_policy(vm, &routing))
            .await
            .map_err(fail)?;
    }
    let apply = |vm: &mut JsValue, info: Option<&Value>| {
        apply_runtime(
            vm,
            &RuntimeFacts {
                node_id: bs.node_id(),
                name: &name,
                info,
                image: &image,
                network: &eg.network,
                user: &user,
                relays: (&relay.0, &relay.1),
                slot_dir: &slot_dir,
                egress: &eg.mode,
                egress_container: eg.egress.as_deref(),
                routing: &routing,
                accel: (!accel.is_empty()).then_some(accel.as_str()),
                shared_ip: Some(eg.ip.as_str()),
            },
        );
    };
    if matches
        && existing.as_ref().and_then(|e| e.pointer("/State/Running")) == Some(&Value::Bool(true))
    {
        if subscription {
            publish_subscription(bs, st, env, vm, false)
                .await
                .map_err(fail)?;
        }
        reconcile_slot_credentials(bs, st, env, vm)
            .await
            .map_err(fail)?;
        apply(vm, existing.as_ref());
        return Ok(BootResult {
            ok: true,
            action: "already-running".into(),
            code: None,
            error: None,
            runtime: vm.get("runtime").map(to_serde),
        });
    }
    let mut previous_network: Option<String> = None;
    let env_broken = kvm && existing.as_ref().is_some_and(kvm_env_incomplete);
    if let Some(ex) = existing.clone().filter(|_| !matches || env_broken) {
        previous_network = ex
            .pointer("/HostConfig/NetworkMode")
            .and_then(Value::as_str)
            .map(str::to_string);
        let was_running = ex.pointer("/State/Running") == Some(&Value::Bool(true));
        let bname = migration_backup_name(&format!("{name}-pre-recreate"), env.now_ms());
        let nets = user_defined_network_names(&ex);
        let endpoints = network_endpoint_snapshot(&ex);
        let ex_id = ex
            .get("Id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if was_running {
            bs.docker()
                .container_action(&ex_id, "stop", Some(10))
                .await
                .map_err(|e| fail(eng(e)))?;
        }
        bs.docker()
            .rename_container(&ex_id, &bname)
            .await
            .map_err(|e| fail(eng(e)))?;
        *backup = Some((bname, was_running, endpoints));
        for net in nets {
            let _ = bs.docker().disconnect_network(&net, &ex_id).await;
        }
        existing = None;
    }
    env.write_worker_files(vm, ipv6)
        .map_err(|e| BootResult::fail("remote_slot_failed", e))?;
    env.ensure_machine_id(vm);
    push_slot_files(bs, st, env, vm, &["run", "seed"])
        .await
        .map_err(fail)?;
    if subscription {
        publish_subscription(bs, st, env, vm, true)
            .await
            .map_err(fail)?;
    }
    let computer = if computer_on {
        let rt = runtime_etc(env, vm, &user);
        match env.computer_files(vm) {
            Some(f) => files::push_cluster_computer(
                bs.s(),
                bs.rng,
                f,
                rt,
                &remote_dir,
                owner_for(bs.host(), vm, env_ref),
            )
            .await
            .map_err(fail)?,
            None => false,
        }
    } else {
        false
    };
    let managed = computer
        && env
            .computer_files(vm)
            .is_some_and(|f| f.iter().any(|(r, _)| r.starts_with(MANAGED_SETTINGS_D_REL)));
    if existing.is_none() {
        migrate_claude_dir(
            bs.s(),
            bs.rng,
            &remote_dir,
            owner_for(bs.host(), vm, env_ref),
        )
        .await
        .map_err(fail)?;
    }
    if kvm {
        let k = shell_quote(&format!("{remote_dir}/kvm"));
        run_remote(
            bs.s(),
            &format!("umask 077 && mkdir -p {k} && chmod 700 {k}"),
            None,
            None,
        )
        .await
        .map_err(fail)?;
        let kvm_fp = env.kvm_fingerprint_files(vm);
        if !kvm_fp.is_empty() {
            files::push_cluster_kvm_fingerprint(
                bs.s(),
                bs.rng,
                kvm_fp,
                &remote_dir,
                owner_for(bs.host(), vm, env_ref),
            )
            .await
            .map_err(fail)?;
        }
    }
    reconcile_slot_credentials(bs, st, env, vm)
        .await
        .map_err(fail)?;
    if let Some(prev) = previous_network.filter(|p| *p != eg.network) {
        crate::remote_slot::release_remote_egress(bs.ns, &prev)
            .await
            .map_err(fail)?;
    }
    let mut action = "started";
    if existing.is_none() {
        let custom_os = vm2_slot::kind::is_custom_os_slot(vm, &ModeOpts::default(), env_ref);
        let remote_root = bs.host().root.trim_end_matches('/').to_string();
        let store = if custom_os {
            resolve_remote_shared_store_dir(
                "",
                &remote_root,
                env_ref.get_or_empty("KIN_REMOTE_SHARED_STORE_DIR"),
            )
        } else {
            String::new()
        };
        let os_dir = if kvm && is_custom_kvm_mode(vm, &ModeOpts::default(), env_ref) {
            let raw = env_ref.get_or_empty("KIN_REMOTE_CRAG_DEBIAN13_OS_DIR");
            if !raw.is_empty() {
                raw.trim().to_string()
            } else if remote_root.is_empty() {
                String::new()
            } else {
                format!("{remote_root}/share/os/crag-debian13")
            }
        } else {
            String::new()
        };
        let custom_user = vm2_slot::kind::slot_user(vm, &ModeOpts::default(), env_ref)
            != vm2_slot::kind::DEFAULT_SLOT_USER;
        let regular = if !kvm && computer {
            regular_etc_names(bs, env, vm, &image).await
        } else {
            Vec::new()
        };
        // A cluster patch 4: persona MAC and computer hostname for a node Docker slot with a
        // computer identity (read only when that slot has one; the body applies the switches).
        let (persona_mac, computer_hostname) = if !kvm && computer {
            let fp = env
                .project_root()
                .join("vms")
                .join(js_s(vm, "id"))
                .join("kvm")
                .join("fingerprint");
            (
                crate::node_spec::local_computer_mac(&fp),
                crate::node_spec::local_computer_hostname(&fp),
            )
        } else {
            (String::new(), String::new())
        };
        let body = slot_container_body(
            vm,
            &BodyOpts {
                image: image.clone(),
                network: eg.network.clone(),
                ip: eg.ip.clone(),
                remote_dir: remote_dir.clone(),
                user: user.clone(),
                routing: routing.clone(),
                accel: accel.clone(),
                subscription,
                computer,
                managed_settings: managed,
                runtime_etc: (computer && custom_user).then_some(true),
                regular_etc_names: regular,
                shared_store_dir: store,
                os_assets_dir: os_dir,
                env_remote_store: env_ref.trimmed("KIN_REMOTE_SHARED_STORE_DIR"),
                env_remote_os_dir: env_ref.trimmed("KIN_REMOTE_CRAG_DEBIAN13_OS_DIR"),
                env_store_mode: env_ref.trimmed("KIN_KVM_STORE_MODE"),
                env_store_blk: env_ref.trimmed("KIN_KVM_STORE_BLK_IMAGE"),
                mac: persona_mac,
                computer_hostname,
            },
            env_ref,
        );
        bs.docker()
            .create_container(&name, &to_js(&body))
            .await
            .map_err(|e| fail(eng(e)))?;
        action = "created";
    }
    bs.docker()
        .container_action(&name, "start", None)
        .await
        .map_err(|e| fail(eng(e)))?;
    if kvm {
        let argv = kvm_bind_chown_argv(&name, vm, env_ref);
        run_remote(
            bs.s(),
            &argv
                .iter()
                .map(|a| shell_quote(a))
                .collect::<Vec<_>>()
                .join(" "),
            Some(Duration::from_millis(15_000)),
            None,
        )
        .await
        .map_err(fail)?;
    }
    let info = bs
        .docker()
        .inspect_container(&name)
        .await
        .map_err(|e| fail(eng(e)))?
        .map(|v| to_serde(&v));
    apply(vm, info.as_ref());
    if let Some((bname, ..)) = backup.take() {
        let _ = bs.docker().remove_container(&bname, true, true).await;
    }
    Ok(BootResult {
        ok: true,
        action: action.into(),
        code: None,
        error: None,
        runtime: vm.get("runtime").map(to_serde),
    })
}

fn runtime_etc(env: &dyn NodeBootEnv, vm: &JsValue, user: &str) -> Option<(String, String)> {
    let e = env.env();
    let name = vm2_slot::kind::slot_user(vm, &ModeOpts::default(), e);
    if name == vm2_slot::kind::DEFAULT_SLOT_USER {
        return None;
    }
    let mut p = user.split(':');
    let uid: u32 = p.next()?.parse().ok()?;
    let gid: u32 = p.next()?.parse().ok()?;
    Some(files::render_slot_passwd_group(
        &name,
        uid,
        gid,
        &vm2_slot::kind::slot_home(vm, &ModeOpts::default(), e),
    ))
}

async fn regular_etc_names(
    bs: &BootSession<'_>,
    env: &dyn NodeBootEnv,
    vm: &JsValue,
    image: &str,
) -> Vec<String> {
    let fp = env
        .project_root()
        .join("vms")
        .join(js_s(vm, "id"))
        .join("kvm")
        .join("fingerprint");
    let candidates = files::local_regular_etc_names(&fp);
    if candidates.is_empty() {
        return Vec::new();
    }
    let path = format!(
        "/images/{}/json",
        vm2_slot::docker_engine::encode_uri_component(image)
    );
    let Ok(res) = bs
        .docker()
        .request("GET", &path, None, Duration::from_secs(30))
        .await
    else {
        return Vec::new();
    };
    if res.status != 200 {
        return Vec::new();
    }
    let ok = serde_json::from_slice::<Value>(&res.body)
        .ok()
        .and_then(|v| {
            v.pointer("/Config/Labels/org.vm2api.regular-etc-targets")
                .and_then(Value::as_str)
                .map(|s| s == "1")
        })
        .unwrap_or(false);
    if ok { candidates } else { Vec::new() }
}

fn backfill_machine(env: &dyn NodeBootEnv, vm: &mut JsValue, ex: &Value) {
    let rows: Vec<String> = ex
        .pointer("/Config/Env")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let get = |k: &str| {
        rows.iter()
            .rev()
            .find_map(|r| r.strip_prefix(&format!("{k}=")).map(str::to_string))
    };
    let machine = vm
        .get("machine")
        .and_then(JsValue::as_object)
        .cloned()
        .unwrap_or_default();
    let mac = {
        let a = vm2_slot::spec::mac_ok(machine.get("mac"));
        if a.is_empty() {
            vm2_slot::spec::mac_ok(get("KIN_KVM_MAC").map(JsValue::from).as_ref())
        } else {
            a
        }
    };
    // readComputerHardwareMac(projectRoot, vm.id): kvm/fingerprint/hardware.json en0_mac || mac.
    let mac = if mac.is_empty() {
        let hw = env
            .project_root()
            .join("vms")
            .join(js_s(vm, "id"))
            .join("kvm")
            .join("fingerprint")
            .join("hardware.json");
        std::fs::read(&hw)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .map(|h| {
                let pick = h
                    .get("en0_mac")
                    .filter(|v| !v.is_null() && v.as_str() != Some(""))
                    .or_else(|| h.get("mac"));
                vm2_slot::spec::mac_ok(pick.map(to_js).as_ref())
            })
            .unwrap_or_default()
    } else {
        mac
    };
    let mac = if mac.is_empty() {
        vm2_slot::spec::mac_ok(
            vm.get("fingerprint")
                .and_then(|f| f.get("hardware"))
                .and_then(|h| h.get("mac")),
        )
    } else {
        mac
    };
    let serial = {
        let a = vm2_slot::spec::disk_serial_ok(machine.get("disk_serial"));
        if a.is_empty() {
            vm2_slot::spec::disk_serial_ok(get("KIN_KVM_DISK_SERIAL").map(JsValue::from).as_ref())
        } else {
            a
        }
    };
    if mac.is_empty() && serial.is_empty() {
        return;
    }
    let mut m = machine.clone();
    let mut changed = false;
    if !mac.is_empty() && m.get("mac").and_then(JsValue::as_str) != Some(mac.as_str()) {
        m.set("mac", mac);
        changed = true;
    }
    if !serial.is_empty() && m.get("disk_serial").and_then(JsValue::as_str) != Some(serial.as_str())
    {
        m.set("disk_serial", serial);
        changed = true;
    }
    if changed {
        if let JsValue::Object(o) = vm {
            o.set("machine", m.clone());
        }
        env.persist_machine(&js_s(vm, "id"), &JsValue::Object(m));
    }
}

/// `updateRemoteSlotRestartPolicy(docker, info, policy)` → changed.
pub async fn update_restart_policy(
    docker: &NodeEngine,
    info: &Value,
    policy: &str,
) -> ClusterResult<bool> {
    let cur = info
        .pointer("/HostConfig/RestartPolicy/Name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("no");
    if cur == policy {
        return Ok(false);
    }
    let id = info.get("Id").and_then(Value::as_str).unwrap_or("");
    docker
        .update_container(
            id,
            &to_js(&json!({"RestartPolicy": {"Name": policy}})),
            Duration::from_millis(15_000),
        )
        .await
        .map_err(eng)?;
    Ok(true)
}

/// `reloadRemoteSlotAdmitted(vm, projectRoot, { routing })`: rewrite + push config, bounce the
/// container; recreate only through [`start_remote_slot`] when the container no longer matches.
pub async fn reload_remote_slot(
    bs: &BootSession<'_>,
    st: &BootState,
    env: &dyn NodeBootEnv,
    images: &dyn ImageSource,
    relays: &dyn RelayPort,
    vm: &mut JsValue,
) -> BootResult {
    match reload_inner(bs, st, env, images, relays, vm).await {
        Ok(r) | Err(r) => r,
    }
}

async fn reload_inner(
    bs: &BootSession<'_>,
    st: &BootState,
    env: &dyn NodeBootEnv,
    images: &dyn ImageSource,
    relays: &dyn RelayPort,
    vm: &mut JsValue,
) -> Result<BootResult, BootResult> {
    let fail = |e: ClusterError| BootResult::from_err(&e);
    let kvm = is_kvm_runtime(vm);
    if !kvm && vm2_slot::capacity::slot_docker_cpus(vm).is_err() {
        return Err(BootResult::fail(
            "invalid_machine",
            "docker_cpus must be 0 (unlimited) or a number from 0.01 to 16",
        ));
    }
    *vm = stamped_vm(vm);
    let routing = env.routing();
    let id = js_s(vm, "id");
    let kernel = js_s(vm, "kernel");
    let image =
        match ensure_node_slot_image(bs, images, &kernel, if kvm { "kvm" } else { "docker" }).await
        {
            Ok(r) => r,
            Err(r) => return Ok(r),
        };
    let egress_image = if kvm {
        match ensure_node_slot_image(bs, images, &kernel, "docker").await {
            Ok(r) => r,
            Err(r) => return Ok(r),
        }
    } else {
        image.clone()
    };
    let owner = slot_owner(bs.host(), vm, env.env());
    let user = format!("{}:{}", owner.uid, owner.gid);
    let remote_dir = crate::manager::remote_slot_dir(bs.host(), &id);
    let slot_dir = env
        .project_root()
        .join("vms")
        .join(&id)
        .to_string_lossy()
        .to_string();
    let subscription = !kvm
        && resolve_kernel_dataplane(vm, &routing) == Some("crag")
        && env.subscription_files(vm).is_some();
    let digest = push_slot_binaries(bs, st, env, vm).await.map_err(fail)?;
    let ipv6 = boot_ipv6(env, vm).await;
    let eg = match ensure_remote_egress(bs, env, vm, &egress_image, &digest, ipv6).await {
        Ok(e) => e,
        Err(r) => return Ok(r),
    };
    let name = container_name(&id);
    let existing = bs
        .docker()
        .inspect_container(&name)
        .await
        .map_err(|e| fail(eng(e)))?
        .map(|v| to_serde(&v));
    let env_ref = env.env();
    let (_, computer_required) = cluster_computer_policy(env, vm);
    let usable = existing.as_ref().is_some_and(|ex| {
        ex.pointer("/Config/Image").and_then(Value::as_str) == Some(image.as_str())
            && ex
                .pointer("/HostConfig/NetworkMode")
                .and_then(Value::as_str)
                == Some(eg.network.as_str())
            && ex
                .pointer("/Config/Labels/kin.vm.layout")
                .and_then(Value::as_str)
                == Some(SLOT_LAYOUT)
            && runtime_label_of(ex) == vm2_slot::kind::runtime_kind(vm).as_str()
            && codex_role_matches(ex, vm)
            && cluster_docker_command_ready(vm, ex, &routing, env_ref)
            && (!subscription || has_cluster_subscription_binds_info(ex, &remote_dir))
            && (!computer_required || has_cluster_computer_binds(ex, &remote_dir))
    });
    if !usable {
        let args = StartArgs {
            recreate: existing.is_some(),
            pinned_image_id: None,
        };
        return Ok(start_with_ipv6(bs, st, env, images, relays, vm, &args, Some(ipv6)).await);
    }
    let ex = existing.unwrap();
    update_restart_policy(bs.docker(), &ex, remote_slot_restart_policy(vm, &routing))
        .await
        .map_err(fail)?;
    let relay = relays.ensure(bs.node_id(), &id).await.map_err(fail)?;
    env.write_worker_files(vm, ipv6)
        .map_err(|e| BootResult::fail("remote_slot_failed", e))?;
    push_slot_files(bs, st, env, vm, &["run", "seed"])
        .await
        .map_err(fail)?;
    if subscription {
        publish_subscription(bs, st, env, vm, true)
            .await
            .map_err(fail)?;
    }
    reconcile_slot_credentials(bs, st, env, vm)
        .await
        .map_err(fail)?;
    let running = ex.pointer("/State/Running") == Some(&Value::Bool(true));
    if kvm && running {
        let argv = kvm_bind_chown_argv(&name, vm, env_ref);
        run_remote(
            bs.s(),
            &argv
                .iter()
                .map(|a| shell_quote(a))
                .collect::<Vec<_>>()
                .join(" "),
            Some(Duration::from_millis(15_000)),
            None,
        )
        .await
        .map_err(fail)?;
        if resolve_kernel_dataplane(vm, &routing) == Some("crag") {
            env.publish_kvm_crag_license(vm)
                .await
                .map_err(|e| BootResult::fail("kvm_crag_license_failed", e))?;
        }
        if !is_custom_kvm_mode(vm, &ModeOpts::default(), env_ref) {
            let mut exec_vm = vm.clone();
            if let JsValue::Object(o) = &mut exec_vm {
                let mut rt = o
                    .get("runtime")
                    .and_then(JsValue::as_object)
                    .cloned()
                    .unwrap_or_default();
                rt.set("container", name.clone());
                rt.set("type", "kvm");
                o.set("runtime", rt);
            }
            let script = KVM_CRAG_APPARMOR_SCRIPT;
            let mut argv = vec![
                "python3".to_string(),
                "-c".into(),
                script.into(),
                "--".into(),
                "systemctl".into(),
                "restart".into(),
                "kin-kernel.service".into(),
            ];
            argv = vm2_slot::slot_exec::slot_exec_argv(
                &exec_vm,
                &argv,
                &vm2_slot::slot_exec::SlotExecOpts {
                    user: Some("0".into()),
                    interactive: true,
                    ..Default::default()
                },
            );
            let mut full = vec!["docker".to_string()];
            full.extend(argv);
            run_remote(
                bs.s(),
                &full
                    .iter()
                    .map(|a| shell_quote(a))
                    .collect::<Vec<_>>()
                    .join(" "),
                Some(Duration::from_millis(60_000)),
                None,
            )
            .await
            .map_err(fail)?;
        }
    } else {
        bs.docker()
            .container_action(&name, if running { "restart" } else { "start" }, None)
            .await
            .map_err(|e| fail(eng(e)))?;
        if kvm {
            let argv = kvm_bind_chown_argv(&name, vm, env_ref);
            run_remote(
                bs.s(),
                &argv
                    .iter()
                    .map(|a| shell_quote(a))
                    .collect::<Vec<_>>()
                    .join(" "),
                Some(Duration::from_millis(15_000)),
                None,
            )
            .await
            .map_err(fail)?;
        }
    }
    let info = bs
        .docker()
        .inspect_container(&name)
        .await
        .map_err(|e| fail(eng(e)))?
        .map(|v| to_serde(&v));
    let accel = vm
        .get("runtime")
        .and_then(|r| r.get("accel"))
        .map(JsValue::to_js_string);
    apply_runtime(
        vm,
        &RuntimeFacts {
            node_id: bs.node_id(),
            name: &name,
            info: info.as_ref(),
            image: &image,
            network: &eg.network,
            user: &user,
            relays: (&relay.0, &relay.1),
            slot_dir: &slot_dir,
            egress: &eg.mode,
            egress_container: eg.egress.as_deref(),
            routing: &routing,
            accel: accel.as_deref().filter(|a| !a.is_empty()),
            shared_ip: Some(eg.ip.as_str()),
        },
    );
    Ok(BootResult {
        ok: true,
        action: if running { "reloaded" } else { "started" }.into(),
        code: None,
        error: None,
        runtime: vm.get("runtime").map(to_serde),
    })
}

/// `docker/kin-kvm/guest/kin-crag-apparmor` (the guest script `kvmCragAppArmorCommand` runs).
pub const KVM_CRAG_APPARMOR_SCRIPT: &str = include_str!("../assets/kin-crag-apparmor");

/// `pushKernelSelection(vm, projectRoot, kernel)` (cluster/remote-slot-files.mjs:523): the baked
/// kernel deploy of a node slot during an install — prepare the remote dir, push the live wrap
/// (required unless CRAG), the CRAG slot payload (required for CRAG / KVM; a non-required failure
/// is ignored like Node's catch), accept the native Claude setup for CRAG, and the KVM kernel
/// selector. `Ok(Value)` is Node's answer (`{ ok, … }` / `{ ok: false, code, error }`); a
/// transport failure of the always-run steps is `Err` (Node throws; the installer maps it).
pub async fn push_kernel_selection(
    bs: &BootSession<'_>,
    st: &BootState,
    env: &dyn NodeBootEnv,
    vm: &JsValue,
    kernel: &str,
) -> ClusterResult<Value> {
    let id = js_s(vm, "id");
    let dir = crate::manager::remote_slot_dir(bs.host(), &id);
    let owner = owner_for(bs.host(), vm, env.env());
    let slot_gen = current_slot_generation(&env.project_root(), &id, vm)?;
    st.prepared
        .ensure(bs.s(), &dir, &id, owner, slot_gen.as_deref())
        .await?;
    let wrap = push_live_wrap(
        bs.s(),
        bs.rng,
        &st.sha,
        &dir,
        &bs.host().root,
        owner,
        env.live_wrap_files(kernel != "crag"),
        false,
    )
    .await?;
    let wrap = match wrap {
        Ok(w) => w,
        Err((code, error)) => {
            return Ok(serde_json::json!({ "ok": false, "code": code, "error": error }));
        }
    };
    let kvm = is_kvm_runtime(vm);
    let require_crag = kernel == "crag" || kvm;
    let pushed = async {
        let payload = env.crag_payload_for(vm, require_crag)?;
        push_crag_slot(
            bs.s(),
            bs.rng,
            &st.sha,
            &dir,
            &bs.host().root,
            owner,
            payload,
            vm2_slot::spec::SeccompProfile::CragV2.text().as_bytes(),
        )
        .await
    }
    .await;
    let crag = match pushed {
        Ok(c) => c,
        Err(e) if require_crag => {
            // `String(error?.message || error).slice(0, 300)` (UTF-16 units).
            let units: Vec<u16> = e.message.encode_utf16().take(300).collect();
            let msg = String::from_utf16_lossy(&units);
            let code = if e.code.is_empty() {
                "kernel_materialize_failed".to_owned()
            } else {
                e.code
            };
            return Ok(serde_json::json!({ "ok": false, "code": code, "error": msg }));
        }
        Err(_) => serde_json::json!({ "ok": true, "pushed": false }),
    };
    // `isNativeNodeVm(vm)`: the node's platform (the session's probed host).
    let native = bs.host().platform == "darwin";
    if kernel == "crag" && !is_codex_vm(vm) && !native {
        accept_remote_native_claude_setup(bs.s(), bs.rng, &dir, owner, "/run/kin/work").await?;
    }
    if kvm {
        push_kvm_kernel_selector(bs.s(), bs.rng, &dir, owner, kernel).await?;
    }
    Ok(serde_json::json!({ "ok": true, "wrap": wrap, "crag": crag }))
}

/// `refreshDockerSlotPayload(vm, projectRoot, { routing, recreate })` (cluster/remote-slot.mjs:1657)
/// for a Docker / KVM node slot (the CRAG runtime admission around a running slot is the
/// caller's): push the CRAG layer onto the existing slot-bin mount, keep a running container whose
/// image and command are current, recreate a running one onto the current image (built when
/// missing), report a stopped one as changed. Node's item `{ id, node_id, ok, image,
/// kernel_changed, restarted, kernel }` / `{ id, node_id, ok: false, code, error }`.
#[allow(clippy::too_many_arguments)]
pub async fn refresh_docker_slot_payload(
    bs: &BootSession<'_>,
    st: &BootState,
    env: &dyn NodeBootEnv,
    images: &dyn ImageSource,
    relays: &dyn RelayPort,
    vm: &mut JsValue,
    recreate: bool,
) -> Value {
    let id = js_s(vm, "id");
    let node_id = bs.node_id().to_owned();
    let fail = |code: &str, error: &str| {
        let units: Vec<u16> = error.encode_utf16().take(300).collect();
        json!({ "id": id, "node_id": node_id, "ok": false,
                "code": if code.is_empty() { "slot_payload_refresh_failed" } else { code },
                "error": String::from_utf16_lossy(&units) })
    };
    let kernel = match vm.get("kernel") {
        Some(k) if k.truthy() && vm2_slot::naming::os_spec(&k.to_js_string()).is_some() => {
            k.to_js_string()
        }
        _ => "ubuntu-24.04".to_owned(),
    };
    let kind = if is_kvm_runtime(vm) { "kvm" } else { "docker" };
    let routing = env.routing();
    let dir = crate::manager::remote_slot_dir(bs.host(), &id);
    let owner = owner_for(bs.host(), vm, env.env());
    // Older images have no CRAG layer: publish the tree onto the slot-bin mount first
    // (`pushCragSlot` prepares the remote dir itself once there is a payload).
    let crag_required = resolve_kernel_dataplane(vm, &routing) == Some("crag");
    let pushed = async {
        let payload = env.crag_payload_for(vm, crag_required)?;
        if payload.is_some() {
            let slot_gen = current_slot_generation(&env.project_root(), &id, vm)?;
            st.prepared
                .ensure(bs.s(), &dir, &id, owner, slot_gen.as_deref())
                .await?;
        }
        push_crag_slot(
            bs.s(),
            bs.rng,
            &st.sha,
            &dir,
            &bs.host().root,
            owner,
            payload,
            vm2_slot::spec::SeccompProfile::CragV2.text().as_bytes(),
        )
        .await
    }
    .await;
    if let Err(e) = pushed {
        return fail(&e.code, &e.message);
    }
    let running = recreate && js_s(vm, "status") == "running";
    if running {
        let r = match images.reference(&kernel, kind) {
            Ok(r) => r,
            Err(e) => return fail(&e.code, &e.message),
        };
        let name = vm
            .get("runtime")
            .and_then(|rt| rt.get("container"))
            .filter(|c| c.truthy())
            .map(JsValue::to_js_string)
            .unwrap_or_else(|| vm2_slot::naming::container_name(&id));
        let info = match crate::remote_slot::inspect(bs.ns, &name).await {
            Ok(i) => i,
            Err(e) => return fail(&e.code, &e.message),
        };
        let current = info.as_ref().is_some_and(|i| {
            i.pointer("/State/Running") == Some(&Value::Bool(true))
                && i.pointer("/Config/Image").and_then(Value::as_str) == Some(r.as_str())
        });
        if current {
            let i = info.as_ref().unwrap_or(&Value::Null);
            if crate::node_spec::cluster_docker_command_ready(vm, i, &routing, env.env()) {
                return json!({ "id": id, "node_id": node_id, "ok": true, "image": r, "kernel_changed": false,
                    "restarted": false, "kernel": { "ok": true, "skipped": true, "reason": "unchanged" } });
            }
            if crate::node_spec::cluster_docker_claude(vm) {
                let boot = start_remote_slot(
                    bs,
                    st,
                    env,
                    images,
                    relays,
                    vm,
                    &StartArgs {
                        recreate: true,
                        pinned_image_id: None,
                    },
                )
                .await;
                if !boot.ok {
                    return json!({ "id": id, "node_id": node_id, "ok": false,
                        "code": boot.code.unwrap_or_else(|| "slot_payload_refresh_failed".into()),
                        "error": boot.error.unwrap_or_else(|| "集群槽切换内核失败".into()), "image": r });
                }
                let action = if boot.action.is_empty() {
                    "recreated".to_owned()
                } else {
                    boot.action
                };
                return json!({ "id": id, "node_id": node_id, "ok": true, "image": r, "kernel_changed": true,
                    "restarted": true, "kernel": { "ok": true, "action": action } });
            }
        }
    }
    let image = match ensure_node_slot_image(bs, images, &kernel, kind).await {
        Ok(r) => r,
        Err(b) => {
            return json!({ "id": id, "node_id": node_id, "ok": false, "code": b.code, "error": b.error });
        }
    };
    if kind == "kvm" {
        if let Err(b) = ensure_node_slot_image(bs, images, &kernel, "docker").await {
            return json!({ "id": id, "node_id": node_id, "ok": false, "code": b.code, "error": b.error });
        }
    }
    if !running {
        return json!({ "id": id, "node_id": node_id, "ok": true, "image": image, "kernel_changed": true,
            "restarted": false, "kernel": { "ok": true, "skipped": true, "reason": "vm_stopped" } });
    }
    let boot = start_remote_slot(
        bs,
        st,
        env,
        images,
        relays,
        vm,
        &StartArgs {
            recreate: true,
            pinned_image_id: None,
        },
    )
    .await;
    if !boot.ok {
        return json!({ "id": id, "node_id": node_id, "ok": false,
            "code": boot.code.unwrap_or_else(|| "slot_payload_refresh_failed".into()),
            "error": boot.error.unwrap_or_else(|| "集群槽换镜像失败".into()), "image": image });
    }
    let action = if boot.action.is_empty() {
        "recreated".to_owned()
    } else {
        boot.action
    };
    json!({ "id": id, "node_id": node_id, "ok": true, "image": image, "kernel_changed": true,
        "restarted": true, "kernel": { "ok": true, "action": action } })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A control plane with the given global routing and no CRAG package.
    struct NoPackageEnv {
        env: SlotEnv,
        routing: JsValue,
    }

    impl NodeBootEnv for NoPackageEnv {
        fn env(&self) -> &SlotEnv {
            &self.env
        }
        fn project_root(&self) -> PathBuf {
            PathBuf::new()
        }
        fn routing(&self) -> JsValue {
            self.routing.clone()
        }
        fn write_worker_files(&self, _: &JsValue, _: bool) -> Result<(), String> {
            Ok(())
        }
        fn live_wrap_files(&self, _: bool) -> Result<Option<Vec<BinFile>>, (String, String)> {
            Ok(None)
        }
        fn crag_payload(&self, _: bool) -> ClusterResult<Option<(Vec<BinFile>, String)>> {
            Ok(None)
        }
        fn slot_binaries(&self) -> Vec<(String, Option<Vec<u8>>)> {
            Vec::new()
        }
        fn now_ms(&self) -> i64 {
            0
        }
    }

    #[test]
    fn auth_push_protects_active_crag_slots_and_names_the_missing_arch() {
        let wrap = json!({ "inference": { "dataplane": "wrap" } });
        let crag = json!({ "inference": { "dataplane": "crag" } });
        let unset = json!({});
        let missing = |arch| AuthCragPush::PackageMissing { arch };
        for (vm, routing, want) in [
            (
                json!({ "dataplane": "official-cc" }),
                &wrap,
                AuthCragPush::ActiveCrag,
            ),
            // Nothing on the record: the slot runs CRAG through the global routing.
            (json!({}), &crag, AuthCragPush::ActiveCrag),
            // No dataplane anywhere: the last kernel install decides.
            (
                json!({ "kernel_installation": { "kernel": "crag" } }),
                &unset,
                AuthCragPush::ActiveCrag,
            ),
            // CRAG once installed, then switched back to `wrap`, by the slot or globally.
            (
                json!({ "dataplane": "wrap", "kernel_installation": { "kernel": "crag" } }),
                &crag,
                missing("amd64"),
            ),
            (
                json!({ "dataplane": "cli-node", "runtime": { "runtime_variant": "crag-v2" } }),
                &wrap,
                missing("amd64"),
            ),
            (
                json!({ "kernel_installation": { "kernel": "crag" } }),
                &wrap,
                missing("amd64"),
            ),
            (json!({ "dataplane": "wrap" }), &crag, missing("amd64")),
            (
                json!({ "runtime": { "arch": "arm64" } }),
                &wrap,
                missing("arm64"),
            ),
        ] {
            let mut vm = vm;
            vm["id"] = json!("vm-1");
            vm["node_id"] = json!("node-1");
            let env = NoPackageEnv {
                env: SlotEnv::empty(),
                routing: to_js(routing),
            };
            let got = auth_crag_payload(&env, &to_js(&vm)).unwrap();
            assert_eq!(got.err(), Some(want), "{vm}");
        }
    }

    fn elf(machine: u8) -> Vec<u8> {
        let mut bytes = vec![0; 64];
        bytes[..6].copy_from_slice(b"\x7fELF\x02\x01");
        bytes[18] = machine;
        bytes
    }

    #[test]
    fn only_amd64_programs_are_pushed_to_a_node() {
        let one = |data| [("kin-egress".to_owned(), data)];
        assert!(require_amd64_binaries(&one(Some(elf(62)))).is_ok());
        assert!(require_amd64_binaries(&one(None)).is_ok());
        for bad in [elf(183), b"#!/bin/sh\n".to_vec(), Vec::new()] {
            let error = require_amd64_binaries(&one(Some(bad))).unwrap_err();
            assert_eq!(error.code, "slot_payload_invalid");
        }
    }
}
