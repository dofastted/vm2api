//! Exit plumbing sequences — ports of `ensureEgressNetwork` (:768),
//! `ensureLocalProxyEgress` (:2366), `startProxyEgress` (:2422),
//! `startEgressProcess` (:1786) / `startEgressContainer` (:1649),
//! `stopEgressProcess` (:1934), `stopProxyEgress` (:2866),
//! `inspectEgressProcessProcfs` (:2097) and `runExclusiveProxyEgress` (:2402),
//! plus the vm2d-only startup claim.
//!
//! Every Docker call goes through [`EgressDocker`], every iptables/ip call
//! through [`HostNet`], every process fact/action through [`HostProcs`], so a
//! test can record the exact sequence and compare it with Node's.

use std::sync::OnceLock;
use std::time::Duration;

/// Process-wide async mutex serializing `start_proxy_egress` and `stop_proxy_egress`
/// to eliminate TOCTOU races on on-disk `egress.json` port allocation and cleanup.
fn egress_lifecycle_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

use super::config::{
    EgressConfigInput, egress_config_body, egress_config_for, proxy_dns_empty_types,
};
use super::helper::{
    ContainerSpecInput, ProcessAction, ProcessFacts, allocated_egress_ports, egress_artifact_id,
    egress_bin_fingerprint, egress_cmdline_matches, egress_container_healthy,
    egress_container_spec, persisted_egress_ports, process_action, resolve_egress_ports,
};
use super::iptables::{IptablesPlan, PlanInput, apply_iptables, iptables_plan, remove_iptables};
use super::subnet::{
    SubnetAllocator, SubnetError, collect_taken_subnets, gateway_of, subnet_pool_config,
};
use super::{EgressDocker, HostNet, HostProcs, NetOps, NetworkCreate, NetworkView};
use crate::jscompat_local::json::{JsObject, JsValue};
use crate::jscompat_local::path as jspath;
use crate::kind::str_or_empty;
use crate::naming::{
    LOCAL_EGRESS_ID, PortPair, bridge_name, chain_name, egress_container_name, egress_run_dir,
    is_local_egress_proxy, local_egress_node_id, network_name, ports_for_proxy,
};
use crate::socks::{bound_proxy_url, proxy_blocked_reason};

/// Where control-plane helpers run (`egressRuntime()`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Runtime {
    Process,
    Container,
}

/// `inspectEgressNetwork` result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EgressNet {
    pub name: String,
    pub subnet: String,
    pub gateway: String,
    pub bridge: String,
    pub reused: bool,
}

/// Everything the exit sequences need from the host and the pool settings.
pub struct Egress<'a, D: EgressDocker, H: HostNet, P: HostProcs> {
    pub docker: &'a D,
    pub host: &'a H,
    pub procs: &'a P,
    pub project_root: &'a str,
    /// `settings.proxy_pool_config` (subnet pool, DNS primary, SVCB default, probe/fsm fields, ipv6).
    pub pool_config: Option<&'a JsObject>,
    pub runtime: Runtime,
    /// Resolved helper binary (`resolveEgressBin`).
    pub bin: &'a str,
    /// `KIN_PROXY_INTERNAL_PROBE=1`.
    pub internal_probe_env: bool,
    /// Container → host path (`toHostPath`), for helper container mounts.
    pub host_root: &'a str,
    /// `nativeDockerPlatform()`.
    pub platform: &'a str,
    /// `VM2API_CONTAINER_NAME || 'vm2api'` (helper image source in container runtime).
    pub self_container: &'a str,
    /// Poll interval of the listener / exit waits (Node: 50 ms; tests use 0).
    pub poll: Duration,
}

/// Outcome of starting (or reusing) one exit helper.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Started {
    pub network: String,
    pub bridge: String,
    pub subnet: String,
    pub gateway: String,
    pub ports: PortPair,
    /// 0 in container runtime (the PID is in another namespace).
    pub pid: u32,
    pub reused: bool,
    pub reloaded: bool,
}

/// Startup claim of one helper (vm2d never rebuilds a helper on restart).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Claim {
    /// Running with exactly the config and binary vm2d would start it with.
    Claimed { pid: u32 },
    /// Running, but its config or binary differs: reported, left alone (a
    /// rebuild would cut every connection through this exit).
    Drift {
        pid: u32,
        config_differs: bool,
        binary_differs: bool,
    },
    /// No owned helper: the exit is down until a boot/repair starts it.
    NotRunning,
    /// Local egress: no helper by design.
    Direct,
}

fn ipv6_enabled(cfg: Option<&JsObject>) -> bool {
    cfg.and_then(|c| c.get("ipv6_enabled")) == Some(&JsValue::Bool(true))
}

/// `configuredDnsUpstream()`.
pub fn configured_dns_upstream(cfg: Option<&JsObject>) -> String {
    match cfg.and_then(|c| c.get("dns_primary")) {
        Some(v) => super::config::dns_upstream_chain(v),
        None => String::new(),
    }
}

/// `{{range .IPAM.Config}}{{.Subnet}}|{{.Gateway}}{{end}}` split on `|`, as Node parses it.
fn ipam_pair(view: &NetworkView) -> (String, String) {
    let text: String = view.ipam.iter().map(|(s, g)| format!("{s}|{g}")).collect();
    let mut parts = text.split('|');
    let subnet = parts.next().unwrap_or("").trim().to_string();
    let gateway = parts.next().unwrap_or("").trim().to_string();
    (subnet, gateway)
}

impl<'a, D: EgressDocker, H: HostNet, P: HostProcs> Egress<'a, D, H, P> {
    fn run_dir(&self, proxy_id: &str) -> String {
        egress_run_dir(self.project_root, proxy_id)
    }

    async fn sleep(&self) {
        if !self.poll.is_zero() {
            tokio::time::sleep(self.poll).await;
        }
    }

    /// `inspectEgressNetwork(proxyId)`; `None` when absent or unreadable.
    pub async fn inspect_egress_network(&self, proxy_id: &str) -> Option<EgressNet> {
        let name = network_name(proxy_id);
        if name.is_empty() {
            return None;
        }
        let view = self.docker.network_inspect(&name).await.ok()??;
        let (subnet, gw) = ipam_pair(&view);
        let gateway = if gw.is_empty() {
            gateway_of(&subnet)
        } else {
            gw
        };
        Some(EgressNet {
            name,
            subnet,
            gateway,
            bridge: bridge_name(proxy_id),
            reused: true,
        })
    }

    /// `subnetArgsOrFallback`: `Ok(None)` = let the daemon pick (bad override).
    async fn subnet_for(
        &self,
        key: &str,
        prefix_override: Option<u32>,
    ) -> Result<Option<String>, SubnetError> {
        let (pool, prefix) = subnet_pool_config(self.pool_config);
        let taken = collect_taken_subnets(self.docker, self.host).await;
        match SubnetAllocator::new(&pool, prefix_override.unwrap_or(prefix), &taken) {
            Ok(mut a) => a.allocate(key).map(Some),
            Err(_) => Ok(None),
        }
    }

    async fn create_network(&self, proxy_id: &str, masquerade: bool) -> Result<EgressNet, String> {
        let name = network_name(proxy_id);
        if name.is_empty() {
            return Err("proxy_id_required".into());
        }
        if let Some(existing) = self
            .inspect_egress_network(proxy_id)
            .await
            .filter(|n| !n.subnet.is_empty())
        {
            return Ok(existing);
        }
        let subnet = match self.subnet_for(egress_artifact_id(proxy_id), None).await {
            Ok(s) => s,
            Err(e) => return Err(e.to_string()),
        };
        let req = NetworkCreate {
            name: name.clone(),
            gateway: subnet.as_deref().map(gateway_of),
            subnet,
            bridge: Some(bridge_name(proxy_id)),
            masquerade,
            vm_label: None,
        };
        if let Err(e) = self.docker.network_create(&req).await {
            // Node returns the CLI's stderr (`Error response from daemon: …`) as the error.
            return Err(match e {
                crate::docker_api::DockerError::Api { message, .. } if !message.is_empty() => {
                    message
                }
                other => other.to_string(),
            });
        }
        match self
            .inspect_egress_network(proxy_id)
            .await
            .filter(|n| !n.subnet.is_empty())
        {
            Some(mut n) => {
                n.reused = false;
                Ok(n)
            }
            None if masquerade => Err("local egress network missing subnet".into()),
            None => Err("egress network missing subnet".into()),
        }
    }

    /// `ensureEgressNetwork(proxyId)`: reuse, else create on a deterministic subnet.
    pub async fn ensure_egress_network(&self, proxy_id: &str) -> Result<EgressNet, String> {
        self.create_network(proxy_id, false).await
    }

    /// `ensureLocalProxyEgress(proxy)`: the masquerade bridge of a local row (no helper).
    pub async fn ensure_local_proxy_egress(&self, proxy: &JsValue) -> Result<EgressNet, String> {
        let id = match proxy.get("id").filter(|v| v.truthy()) {
            Some(v) => v.to_js_string(),
            None => LOCAL_EGRESS_ID.to_string(),
        };
        self.create_network(&id, true).await
    }

    /// `ensureProxyEgress(projectRoot, proxy)` under the exit's lane.
    pub async fn ensure_proxy_egress(
        &self,
        ops: &NetOps,
        proxy: &JsValue,
    ) -> Result<Option<Started>, String> {
        if is_local_egress_proxy(Some(proxy)) {
            return self.ensure_local_proxy_egress(proxy).await.map(|_| None);
        }
        let key = self.run_dir(&str_or_empty(proxy.get("id")));
        ops.exclusive(&key, async {
            self.start_proxy_egress(proxy, None).await.map(Some)
        })
        .await
    }

    /// The config `startProxyEgress` would write for `proxy` on `ports` / `listen_host`.
    pub fn wanted_config(
        &self,
        proxy: &JsValue,
        proxy_url: &str,
        listen_host: &str,
        ports: PortPair,
    ) -> JsObject {
        let dns_upstream = configured_dns_upstream(self.pool_config);
        let listen_tcp = format!("{listen_host}:{}", ports.tcp);
        let listen_dns = format!("{listen_host}:{}", ports.dns);
        egress_config_for(&EgressConfigInput {
            proxy_id: &str_or_empty(proxy.get("id")),
            proxy_url,
            listen_tcp: &listen_tcp,
            listen_dns: &listen_dns,
            dns_upstream: Some(&dns_upstream),
            dns_empty_types: proxy_dns_empty_types(Some(proxy)),
            domain_forward: proxy.get("domain_forward") == Some(&JsValue::Bool(true)),
            routes: Vec::new(),
            pool_config: self.pool_config,
            proxy: Some(proxy),
            internal_probe_env: self.internal_probe_env,
        })
    }

    /// `startProxyEgress(projectRoot, proxy, { ports })`: network → iptables → helper → listening.
    pub async fn start_proxy_egress(
        &self,
        proxy: &JsValue,
        ports: Option<PortPair>,
    ) -> Result<Started, String> {
        let _lifecycle_guard = egress_lifecycle_lock().lock().await;
        let v6 = ipv6_enabled(self.pool_config);
        if let Some(b) = proxy_blocked_reason(Some(proxy), v6) {
            return Err(b.into());
        }
        let proxy_id = str_or_empty(proxy.get("id"));
        let proxy_url = bound_proxy_url(Some(proxy), v6).map_err(|e| e.to_string())?;
        if proxy_id.is_empty() || proxy_url.is_empty() {
            return Err("bound SOCKS5 id and url required; refusing fallback".into());
        }
        let net = self.ensure_egress_network(&proxy_id).await?;
        let listen_host = if net.gateway.is_empty() {
            gateway_of(&net.subnet)
        } else {
            net.gateway.clone()
        };
        if listen_host.is_empty() {
            return Err("egress network gateway missing".into());
        }
        let ports = match ports {
            Some(p) => p,
            None => resolve_egress_ports(self.project_root, &proxy_id)?,
        };
        let plan = iptables_plan(&PlanInput {
            chain: &chain_name(&proxy_id),
            bridge: &net.bridge,
            subnet: &net.subnet,
            tcp_port: ports.tcp,
            dns_port: ports.dns,
        });
        apply_iptables(&plan, self.host).await?;
        let cfg = self.wanted_config(proxy, &proxy_url, &listen_host, ports);
        let started = self
            .start_egress_process(&proxy_id, &cfg, ports, &listen_host)
            .await?;
        let owner = if ports.tcp > 0 { started.0 } else { 0 };
        match self.wait_for_listen(&listen_host, ports.tcp, owner).await {
            None => return Err("egress_listener_probe_unavailable".into()),
            Some(false) => {
                return Err(format!(
                    "kin-egress {listen_host}:{} did not listen",
                    ports.tcp
                ));
            }
            Some(true) => {}
        }
        Ok(Started {
            network: net.name,
            bridge: net.bridge,
            subnet: net.subnet,
            gateway: listen_host,
            ports,
            pid: started.0,
            reused: started.1,
            reloaded: started.2,
        })
    }

    /// `waitForEgressListen(host, port, ownerPid)`: up to 8 s.
    async fn wait_for_listen(&self, host: &str, port: u32, owner: u32) -> Option<bool> {
        let attempts = if self.poll.is_zero() {
            1
        } else {
            (8000 / self.poll.as_millis().max(1)) as usize
        };
        for _ in 0..attempts.max(1) {
            match self.procs.listening(host, port, owner) {
                Some(false) => self.sleep().await,
                other => return other,
            }
        }
        Some(false)
    }

    /// `waitPortReleased(host, port)`: up to 3 s.
    async fn wait_port_released(&self, host: &str, port: u32) -> Result<(), String> {
        let attempts = if self.poll.is_zero() {
            1
        } else {
            (3000 / self.poll.as_millis().max(1)) as usize
        };
        for _ in 0..attempts.max(1) {
            match self.procs.listening(host, port, 0) {
                Some(false) => return Ok(()),
                None => return Err("egress_listener_probe_unavailable".into()),
                Some(true) => self.sleep().await,
            }
        }
        Err("egress_port_busy".into())
    }

    fn owns(&self, pid: u32, cfg_path: &str, allow_deleted: bool) -> bool {
        pid > 0
            && self.procs.alive(pid)
            && (allow_deleted || !self.procs.exe(pid).ends_with(" (deleted)"))
            && egress_cmdline_matches(&self.procs.cmdline(pid), cfg_path)
    }

    fn stale_pids(&self, cfg_path: &str, except: u32) -> Vec<u32> {
        self.procs
            .egress_pids()
            .into_iter()
            .filter(|p| *p != except && self.owns(*p, cfg_path, true))
            .collect()
    }

    fn read_pid(path: &str) -> u32 {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    }

    /// `egressPidsForProxyConfig(projectRoot, proxyId)`.
    pub fn egress_pids_for_proxy_config(&self, proxy_id: &str) -> Vec<u32> {
        let dir = self.run_dir(proxy_id);
        let cfg = jspath::join(&[&dir, "egress.json"]);
        let recorded = Self::read_pid(&jspath::join(&[&dir, "egress.pid"]));
        let mut pids = self.stale_pids(&cfg, 0);
        if self.owns(recorded, &cfg, true) && !pids.contains(&recorded) {
            pids.push(recorded);
        }
        pids
    }

    /// `stopOwnedEgress(pid)`: TERM, wait up to 8 s, KILL, wait up to 3 s.
    async fn stop_owned(&self, pid: u32) -> Result<(), String> {
        if !self.procs.signal(pid, "TERM") && self.procs.alive(pid) {
            return Err("egress_stop_failed".into());
        }
        let rounds = |ms: u128| {
            if self.poll.is_zero() {
                1
            } else {
                (ms / self.poll.as_millis().max(1)) as usize
            }
        };
        for _ in 0..rounds(8000) {
            if !self.procs.alive(pid) {
                return Ok(());
            }
            self.sleep().await;
        }
        if !self.procs.alive(pid) {
            return Ok(());
        }
        if !self.procs.signal(pid, "KILL") && self.procs.alive(pid) {
            return Err("egress_kill_failed".into());
        }
        for _ in 0..rounds(3000) {
            if !self.procs.alive(pid) {
                return Ok(());
            }
            self.sleep().await;
        }
        Err("egress_reap_timeout".into())
    }

    async fn remove_leftover_container(&self, proxy_id: &str) -> Result<(), String> {
        let name = egress_container_name(proxy_id);
        match self.docker.egress_container(&name).await {
            Ok(Some(_)) => match self.docker.remove(&name, true).await {
                Ok(()) | Err(crate::docker_api::DockerError::NotFound) => Ok(()),
                Err(e) => Err(format!("egress_container_remove_failed: {e}")),
            },
            _ => Ok(()),
        }
    }

    /// `startEgressProcess(...)` for a per-exit helper: `(pid, reused, reloaded)`.
    pub async fn start_egress_process(
        &self,
        proxy_id: &str,
        cfg: &JsObject,
        ports: PortPair,
        listen_host: &str,
    ) -> Result<(u32, bool, bool), String> {
        if listen_host.is_empty() {
            return Err("egress listen host required".into());
        }
        let dir = self.run_dir(proxy_id);
        // `fs.mkdirSync(dir, { recursive: true, mode: 0o700 })` (egress.mjs:1817).
        {
            use std::os::unix::fs::DirBuilderExt as _;
            let _ = std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir);
        }
        let cfg_path = jspath::join(&[&dir, "egress.json"]);
        let body = egress_config_body(cfg);
        if self.runtime == Runtime::Container {
            return self
                .start_container(proxy_id, &dir, &cfg_path, &body, ports, listen_host)
                .await;
        }
        let pid_file = jspath::join(&[&dir, "egress.pid"]);
        let fp_file = jspath::join(&[&dir, "egress.binfp"]);
        let bin_fp = egress_bin_fingerprint(std::path::Path::new(self.bin));
        let existing = Self::read_pid(&pid_file);
        let config_matches = self.owns(existing, &cfg_path, false);
        let listen_tcp = format!("{listen_host}:{}", ports.tcp);
        let listen_dns = format!("{listen_host}:{}", ports.dns);
        if config_matches {
            let running_fp = std::fs::read_to_string(&fp_file)
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            let legacy_exe_fp = if running_fp.is_empty() && !bin_fp.is_empty() {
                let exe = self.procs.exe(existing);
                if exe.is_empty() || exe.ends_with(" (deleted)") {
                    String::new()
                } else {
                    egress_bin_fingerprint(std::path::Path::new(&exe))
                }
            } else {
                String::new()
            };
            let facts = ProcessFacts {
                config_matches,
                old_body: std::fs::read_to_string(&cfg_path).ok(),
                running_fp,
                legacy_exe_fp,
                stale_pids: self.stale_pids(&cfg_path, existing).len(),
            };
            match process_action(&facts, &body, &bin_fp, &listen_tcp, &listen_dns) {
                ProcessAction::Reuse => return Ok((existing, true, false)),
                ProcessAction::Reload => {
                    write_atomic(&cfg_path, &body)?;
                    self.procs.signal(existing, "HUP");
                    return Ok((existing, true, true));
                }
                ProcessAction::Restart => {}
            }
        }
        self.remove_leftover_container(proxy_id).await?;
        let port_owner = self.procs.listener_pid(ports.tcp);
        if port_owner != 0 && !self.owns(port_owner, &cfg_path, true) {
            return Err("egress_port_busy".into());
        }
        let mut superseded: Vec<u32> = Vec::new();
        let mut push = |p: u32| {
            if p != 0 && !superseded.contains(&p) {
                superseded.push(p);
            }
        };
        if config_matches {
            push(existing);
        }
        for p in self.stale_pids(&cfg_path, 0) {
            push(p);
        }
        push(port_owner);
        for pid in &superseded {
            self.stop_owned(*pid).await?;
        }
        if ports.tcp > 0 {
            self.wait_port_released(listen_host, ports.tcp).await?;
        }
        if ports.dns > 0 {
            self.wait_port_released(listen_host, ports.dns).await?;
        }
        if !std::path::Path::new(self.bin).exists() {
            return Err(format!(
                "{} binary not found: {}",
                bin_base(self.bin),
                self.bin
            ));
        }
        write_0600(&cfg_path, &body)?;
        let spawned = self.procs.spawn_helper(self.bin, &cfg_path)?;
        let real = if ports.tcp > 0 {
            self.wait_listener_pid(ports.tcp).await
        } else {
            spawned
        };
        if real == 0 {
            return Err(format!(
                "{} {listen_tcp} did not listen",
                bin_base(self.bin)
            ));
        }
        write_0600(&pid_file, &format!("{real}\n"))?;
        write_0600(&fp_file, &format!("{bin_fp}\n"))?;
        Ok((real, false, false))
    }

    async fn wait_listener_pid(&self, port: u32) -> u32 {
        let attempts = if self.poll.is_zero() {
            1
        } else {
            (8000 / self.poll.as_millis().max(1)) as usize
        };
        for _ in 0..attempts.max(1) {
            let p = self.procs.listener_pid(port);
            if p != 0 {
                return p;
            }
            self.sleep().await;
        }
        0
    }

    async fn start_container(
        &self,
        proxy_id: &str,
        dir: &str,
        cfg_path: &str,
        body: &str,
        ports: PortPair,
        listen_host: &str,
    ) -> Result<(u32, bool, bool), String> {
        let bin_fp = egress_bin_fingerprint(std::path::Path::new(self.bin));
        if bin_fp.is_empty() {
            return Err(format!(
                "{} binary not found: {}",
                bin_base(self.bin),
                self.bin
            ));
        }
        let image = match self.docker.container_image(self.self_container).await {
            Ok(Some(i)) if !i.is_empty() => i,
            _ => return Err("egress_image_unknown".into()),
        };
        let details = self
            .docker
            .inspect(self.self_container)
            .await
            .map_err(|_| "egress_mount_inspect_unavailable".to_owned())?;
        let mounts = details
            .inspected
            .mounts
            .as_ref()
            .map(|v| {
                crate::host_path::parse_mounts(&crate::jscompat_local::json::stringify(v), "/")
            })
            .unwrap_or_default();
        let mapping =
            crate::host_path::build_host_map(self.project_root, self.host_root, &mounts, "/");
        let host_dir = crate::host_path::map_host_path(dir, &mapping, "/");
        let host_bin_dir =
            crate::host_path::map_host_path(&jspath::dirname(self.bin), &mapping, "/");
        let bin_name = jspath::basename(self.bin);
        let spec = egress_container_spec(&ContainerSpecInput {
            proxy_id,
            body,
            host_dir: &host_dir,
            host_bin_dir: &host_bin_dir,
            bin_name: &bin_name,
            image: &image,
            bin_fingerprint: &bin_fp,
            platform: self.platform,
        });
        let existing = self
            .docker
            .egress_container(&spec.name)
            .await
            .map_err(|_| "egress_container_inspect_unavailable".to_string())?;
        if let Some(e) = existing
            .as_ref()
            .filter(|e| egress_container_healthy(Some(e)))
        {
            if e.digest == spec.digest
                && e.reload == "hup"
                && std::path::Path::new(cfg_path).exists()
            {
                if std::fs::read_to_string(cfg_path).is_ok_and(|b| b == body) {
                    return Ok((0, true, false));
                }
                write_atomic(cfg_path, body)?;
                if self.docker.kill(&spec.name, "HUP").await.is_ok() {
                    return Ok((0, true, true));
                }
            }
        }
        for pid in self.egress_pids_for_proxy_config(proxy_id) {
            self.stop_owned(pid).await?;
        }
        let _ = std::fs::remove_file(jspath::join(&[dir, "egress.pid"]));
        if existing.is_some() {
            match self.docker.remove(&spec.name, true).await {
                Ok(()) | Err(crate::docker_api::DockerError::NotFound) => {}
                Err(e) => return Err(format!("egress_container_remove_failed: {e}")),
            }
        }
        for port in [ports.tcp, ports.dns] {
            if port > 0 {
                self.wait_port_released(listen_host, port).await?;
            }
        }
        write_0600(cfg_path, body)?;
        self.docker
            .run_egress_container(&spec.args)
            .await
            .map_err(|e| format!("egress_container_failed: {e}"))?;
        Ok((0, false, false))
    }

    /// `stopEgressProcess(projectRoot, proxyId)`: pending pids (still exiting) or done.
    pub async fn stop_egress_process(&self, proxy_id: &str) -> Result<Vec<u32>, String> {
        let dir = self.run_dir(proxy_id);
        let cfg_path = jspath::join(&[&dir, "egress.json"]);
        if self.runtime == Runtime::Container {
            match self
                .docker
                .remove(&egress_container_name(proxy_id), true)
                .await
            {
                Ok(()) | Err(crate::docker_api::DockerError::NotFound) => {}
                Err(_) => return Err("egress_stop_failed".into()),
            }
        } else if self.remove_leftover_container(proxy_id).await.is_err() {
            return Err("egress_stop_failed".into());
        }
        let mut pending = Vec::new();
        for pid in self.egress_pids_for_proxy_config(proxy_id) {
            if !self.procs.signal(pid, "TERM") && self.procs.alive(pid) {
                return Err("egress_stop_failed".into());
            }
            if self.owns(pid, &cfg_path, true) {
                pending.push(pid);
            }
        }
        if pending.is_empty() {
            match std::fs::remove_file(jspath::join(&[&dir, "egress.pid"])) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("egress_pid_cleanup_failed: {e}")),
            }
        }
        Ok(pending)
    }

    /// `stopProxyEgress(projectRoot, proxyId, { subnet })`: rules, helper, network.
    pub async fn stop_proxy_egress(
        &self,
        proxy_id: &str,
        subnet: Option<&str>,
    ) -> Result<bool, String> {
        if local_egress_node_id(proxy_id).is_some() {
            return Ok(false);
        }
        let _lifecycle_guard = egress_lifecycle_lock().lock().await;
        let net = self.inspect_egress_network(proxy_id).await;
        let persisted = persisted_egress_ports(self.project_root, proxy_id);
        let (ports, tcp_collides, dns_collides) = match persisted {
            Some(p) => (p, false, false),
            None => {
                let fallback = ports_for_proxy(proxy_id);
                let used = allocated_egress_ports(self.project_root, proxy_id);
                let tcp_c = used.contains(&fallback.tcp);
                let dns_c = used.contains(&fallback.dns);
                if tcp_c || dns_c {
                    eprintln!(
                        "[egress] stop_proxy_egress({proxy_id}): persisted egress.json missing and fallback ports ({}/{}) collide (tcp={tcp_c}, dns={dns_c}) with another active proxy; using bridge-scoped INPUT cleanup for collided rules",
                        fallback.tcp, fallback.dns
                    );
                }
                (fallback, tcp_c, dns_c)
            }
        };
        let bridge = bridge_name(proxy_id);
        let subnet = subnet
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                net.as_ref()
                    .map(|n| n.subnet.clone())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| "0.0.0.0/0".to_string());
        let mut plan: IptablesPlan = iptables_plan(&PlanInput {
            chain: &chain_name(proxy_id),
            bridge: &bridge,
            subnet: &subnet,
            tcp_port: ports.tcp,
            dns_port: ports.dns,
        });
        if tcp_collides || dns_collides {
            // Skip only the specific port-keyed INPUT rule(s) whose fallback port collides:
            // - TCP multiport rule (`--dports {tcp},{dns}`) depends on both tcp & dns
            // - UDP rule (`--dport {dns}`) depends only on dns
            plan.del.retain(|args| {
                if !args.iter().any(|a| a == "INPUT") {
                    return true;
                }
                let is_udp = args.windows(2).any(|w| w[0] == "-p" && w[1] == "udp");
                if is_udp {
                    !dns_collides
                } else {
                    !(tcp_collides || dns_collides)
                }
            });
        }
        remove_iptables(&plan, self.host).await;
        if tcp_collides || dns_collides {
            // Bridge-scoped exact cleanup: inspect `filter/INPUT` and delete only rules bound to
            // this proxy's unique bridge interface (`-i <bridge>`), preventing host rule residue
            // without ever touching another proxy's rules.
            let list_args: Vec<String> = ["-t", "filter", "-S", "INPUT"]
                .iter()
                .map(|s| (*s).to_string())
                .collect();
            let listed = self.host.iptables(&list_args).await;
            if listed.ok && !listed.stdout.is_empty() {
                for line in listed.stdout.lines() {
                    let tokens: Vec<&str> = line.split_whitespace().collect();
                    if tokens.first() == Some(&"-A")
                        && tokens.get(1) == Some(&"INPUT")
                        && tokens.windows(2).any(|w| w[0] == "-i" && w[1] == bridge)
                    {
                        let mut del_args =
                            vec!["-t".to_string(), "filter".to_string(), "-D".to_string()];
                        del_args.extend(tokens[1..].iter().map(|s| (*s).to_string()));
                        let _ = self.host.iptables(&del_args).await;
                    }
                }
            }
        }
        let _ = self.stop_egress_process(proxy_id).await;
        if let Some(n) = net {
            let _ = self.docker.network_remove(&n.name).await;
        }
        Ok(true)
    }

    /// `inspectEgressProcessProcfs(projectRoot, proxyId)`: `(pid, listen_tcp)` of an owned helper.
    pub fn helper_status(&self, proxy_id: &str) -> Option<(u32, String)> {
        let dir = self.run_dir(proxy_id);
        let pid = Self::read_pid(&jspath::join(&[&dir, "egress.pid"]));
        let cfg = jspath::join(&[&dir, "egress.json"]);
        if !self.owns(pid, &cfg, false) {
            return None;
        }
        Some((
            pid,
            super::helper::read_egress_listen_tcp(self.project_root, proxy_id),
        ))
    }

    /// vm2d startup: claim the helper of each exit in use. Reads only — no
    /// signal, no spawn, no docker mutation — so a control-plane restart never
    /// cuts a slot's connections or moves its exit.
    pub async fn claim(&self, proxy: &JsValue) -> Claim {
        if is_local_egress_proxy(Some(proxy)) {
            return Claim::Direct;
        }
        let proxy_id = str_or_empty(proxy.get("id"));
        let dir = self.run_dir(&proxy_id);
        let cfg_path = jspath::join(&[&dir, "egress.json"]);
        let on_disk = std::fs::read_to_string(&cfg_path).ok();
        let wanted = self.claim_wanted_body(proxy, &proxy_id).await;
        let bin_fp = egress_bin_fingerprint(std::path::Path::new(self.bin));
        match self.runtime {
            Runtime::Process => {
                let Some((pid, _)) = self.helper_status(&proxy_id) else {
                    return Claim::NotRunning;
                };
                let running_fp = std::fs::read_to_string(jspath::join(&[&dir, "egress.binfp"]))
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                let config_differs = wanted.is_none() || on_disk != wanted;
                let binary_differs = bin_fp.is_empty() || running_fp != bin_fp;
                if config_differs || binary_differs {
                    Claim::Drift {
                        pid,
                        config_differs,
                        binary_differs,
                    }
                } else {
                    Claim::Claimed { pid }
                }
            }
            Runtime::Container => {
                let name = egress_container_name(&proxy_id);
                match self.docker.egress_container(&name).await {
                    Ok(Some(st)) if egress_container_healthy(Some(&st)) => {
                        let config_differs = wanted.is_none() || on_disk != wanted;
                        let binary_differs = bin_fp.is_empty() || st.bin != bin_fp;
                        if config_differs || binary_differs {
                            Claim::Drift {
                                pid: st.pid,
                                config_differs,
                                binary_differs,
                            }
                        } else {
                            Claim::Claimed { pid: st.pid }
                        }
                    }
                    _ => Claim::NotRunning,
                }
            }
        }
    }

    /// The body a start would write now, using the started port pair and the
    /// live network's gateway (no allocation, no creation).
    async fn claim_wanted_body(&self, proxy: &JsValue, proxy_id: &str) -> Option<String> {
        let v6 = ipv6_enabled(self.pool_config);
        let url = bound_proxy_url(Some(proxy), v6).ok()?;
        let net = self.inspect_egress_network(proxy_id).await?;
        let host = if net.gateway.is_empty() {
            gateway_of(&net.subnet)
        } else {
            net.gateway
        };
        let ports = persisted_egress_ports(self.project_root, proxy_id)?;
        Some(egress_config_body(
            &self.wanted_config(proxy, &url, &host, ports),
        ))
    }
}

fn bin_base(bin: &str) -> String {
    let b = jspath::basename(bin);
    if b.is_empty() { "kin-proxy".into() } else { b }
}

fn write_0600(path: &str, body: &str) -> Result<(), String> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| e.to_string())?;
    f.write_all(body.as_bytes()).map_err(|e| e.to_string())
}

/// `writeConfigAtomic(file, body)`: 0600 temp file + rename.
fn write_atomic(path: &str, body: &str) -> Result<(), String> {
    let hex = crate::util::random_hex(4).map_err(|e| e.to_string())?;
    let tmp = format!("{path}.{}.{hex}.tmp", std::process::id());
    write_0600(&tmp, body)?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod stop_proxy_egress_tests {
    use super::*;
    use crate::docker_api::{
        ContainerDetails, DockerApi, DockerError, ExecOutput, ExecRequest, MemoryDocker,
        NetworkInfo, UpdateRequest,
    };
    use crate::egress::{CmdOut, ContainerRow, EgressContainerState};
    use crate::spec::ContainerSpec;
    use std::sync::Mutex;

    #[derive(Default)]
    struct DummyDocker(MemoryDocker);

    impl DockerApi for DummyDocker {
        async fn inspect(&self, name: &str) -> Result<ContainerDetails, DockerError> {
            self.0.inspect(name).await
        }
        async fn create(&self, spec: &ContainerSpec) -> Result<String, DockerError> {
            self.0.create(spec).await
        }
        async fn start(&self, name: &str) -> Result<(), DockerError> {
            self.0.start(name).await
        }
        async fn stop(&self, name: &str, timeout_secs: u32) -> Result<(), DockerError> {
            self.0.stop(name, timeout_secs).await
        }
        async fn remove(&self, name: &str, force: bool) -> Result<(), DockerError> {
            self.0.remove(name, force).await
        }
        async fn exec(&self, name: &str, req: &ExecRequest) -> Result<ExecOutput, DockerError> {
            self.0.exec(name, req).await
        }
        async fn update(&self, id: &str, req: &UpdateRequest) -> Result<(), DockerError> {
            self.0.update(id, req).await
        }
        async fn image_id(&self, reference: &str) -> Result<Option<String>, DockerError> {
            self.0.image_id(reference).await
        }
        async fn networks(&self) -> Result<Vec<NetworkInfo>, DockerError> {
            self.0.networks().await
        }
    }

    impl EgressDocker for DummyDocker {
        async fn network_inspect(&self, _name: &str) -> Result<Option<NetworkView>, DockerError> {
            Ok(None)
        }
        async fn network_subnets(&self) -> Result<Vec<String>, DockerError> {
            Ok(Vec::new())
        }
        async fn network_names(&self) -> Result<Vec<String>, DockerError> {
            Ok(Vec::new())
        }
        async fn network_create(&self, _req: &NetworkCreate) -> Result<bool, DockerError> {
            Ok(true)
        }
        async fn network_remove(&self, _name: &str) -> Result<(), DockerError> {
            Ok(())
        }
        async fn network_connect(
            &self,
            _network: &str,
            _container: &str,
        ) -> Result<(), DockerError> {
            Ok(())
        }
        async fn egress_container(
            &self,
            _name: &str,
        ) -> Result<Option<EgressContainerState>, DockerError> {
            Ok(None)
        }
        async fn run_egress_container(&self, _argv: &[String]) -> Result<(), DockerError> {
            Ok(())
        }
        async fn kill(&self, _name: &str, _signal: &str) -> Result<(), DockerError> {
            Ok(())
        }
        async fn container_image(&self, _name: &str) -> Result<Option<String>, DockerError> {
            Ok(None)
        }
        async fn container_rows(&self) -> Result<Vec<ContainerRow>, DockerError> {
            Ok(Vec::new())
        }
    }

    #[derive(Default)]
    struct RecordingHostNet {
        calls: Mutex<Vec<Vec<String>>>,
        input_rules_stdout: Mutex<String>,
    }
    impl HostNet for RecordingHostNet {
        async fn iptables(&self, args: &[String]) -> CmdOut {
            self.calls.lock().unwrap().push(args.to_vec());
            let is_list_input = args.windows(2).any(|w| w[0] == "-S" && w[1] == "INPUT");
            CmdOut {
                ok: true,
                stdout: if is_list_input {
                    self.input_rules_stdout.lock().unwrap().clone()
                } else {
                    String::new()
                },
                stderr: String::new(),
            }
        }
        async fn ip(&self, _args: &[String]) -> CmdOut {
            CmdOut {
                ok: true,
                stdout: String::new(),
                stderr: String::new(),
            }
        }
    }

    struct DummyProcs;
    impl HostProcs for DummyProcs {
        fn alive(&self, _pid: u32) -> bool {
            false
        }
        fn cmdline(&self, _pid: u32) -> String {
            String::new()
        }
        fn exe(&self, _pid: u32) -> String {
            String::new()
        }
        fn egress_pids(&self) -> Vec<u32> {
            Vec::new()
        }
        fn listener_pid(&self, _port: u32) -> u32 {
            0
        }
        fn listening(&self, _host: &str, _port: u32, _owner: u32) -> Option<bool> {
            Some(false)
        }
        fn signal(&self, _pid: u32, _sig: &str) -> bool {
            true
        }
        fn spawn_helper(&self, _bin: &str, _cfg: &str) -> Result<u32, String> {
            Ok(1)
        }
    }

    #[tokio::test]
    async fn skips_input_port_deletions_when_persisted_ports_missing_and_fallback_collides() {
        let tmp = std::env::temp_dir().join(format!(
            "vm2-egress-stop-collision-{}",
            crate::util::random_hex(6).unwrap()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let root = tmp.to_string_lossy().to_string();

        let target_id = "px-target";
        let other_id = "px-other";
        let fallback = ports_for_proxy(target_id);

        // Simulate `px-other` holding the exact fallback TCP/DNS port pair of `px-target`,
        // while `px-target` has no persisted `egress.json`.
        let other_dir = egress_run_dir(&root, other_id);
        std::fs::create_dir_all(&other_dir).unwrap();
        std::fs::write(
            jspath::join(&[&other_dir, "egress.json"]),
            format!(
                r#"{{"listen_tcp":"172.24.0.1:{}","listen_dns":"172.24.0.1:{}"}}"#,
                fallback.tcp, fallback.dns
            ),
        )
        .unwrap();

        let docker = DummyDocker::default();
        let host = RecordingHostNet::default();
        let procs = DummyProcs;
        let egress = Egress {
            docker: &docker,
            host: &host,
            procs: &procs,
            project_root: &root,
            pool_config: None,
            runtime: Runtime::Process,
            bin: "/bin/true",
            internal_probe_env: false,
            host_root: &root,
            platform: "",
            self_container: "vm2api",
            poll: Duration::ZERO,
        };

        assert!(egress.stop_proxy_egress(target_id, None).await.unwrap());
        let calls = host.calls.lock().unwrap().clone();
        assert!(
            !calls.is_empty(),
            "chain/PREROUTING/FORWARD cleanup should still run"
        );
        assert!(
            calls
                .iter()
                .all(|args| !(args.iter().any(|a| a == "-D") && args.iter().any(|a| a == "INPUT"))),
            "port-keyed INPUT -D deletions must be skipped when fallback ports collide: {calls:?}"
        );

        // Partial collision: only TCP collides, DNS does not -> UDP INPUT rule is still deleted.
        std::fs::write(
            jspath::join(&[&other_dir, "egress.json"]),
            format!(
                r#"{{"listen_tcp":"172.24.0.1:{}","listen_dns":"172.24.0.1:65432"}}"#,
                fallback.tcp
            ),
        )
        .unwrap();
        host.calls.lock().unwrap().clear();
        assert!(egress.stop_proxy_egress(target_id, None).await.unwrap());
        let partial_calls = host.calls.lock().unwrap().clone();
        assert!(
            partial_calls
                .iter()
                .any(|args| args.iter().any(|a| a == "-D")
                    && args.iter().any(|a| a == "INPUT")
                    && args.windows(2).any(|w| w[0] == "-p" && w[1] == "udp")),
            "non-colliding UDP INPUT rule must still be deleted: {partial_calls:?}"
        );
        assert!(
            partial_calls
                .iter()
                .all(|args| !(args.iter().any(|a| a == "-D")
                    && args.iter().any(|a| a == "INPUT")
                    && args.windows(2).any(|w| w[0] == "-p" && w[1] == "tcp"))),
            "colliding TCP INPUT rule must be skipped: {partial_calls:?}"
        );

        // Bridge-scoped exact cleanup when `-S INPUT` reports live rules for both target & other.
        let target_bridge = bridge_name(target_id);
        let other_bridge = bridge_name(other_id);
        *host.input_rules_stdout.lock().unwrap() = format!(
            "-P INPUT ACCEPT\n\
             -A INPUT -i {target_bridge} -s 172.24.1.0/24 -d 172.24.1.0/24 -p tcp -m multiport --dports 31001,31002 -j ACCEPT\n\
             -A INPUT -i {other_bridge} -s 172.24.2.0/24 -d 172.24.2.0/24 -p tcp -m multiport --dports {},{} -j ACCEPT\n",
            fallback.tcp, fallback.dns
        );
        std::fs::write(
            jspath::join(&[&other_dir, "egress.json"]),
            format!(
                r#"{{"listen_tcp":"172.24.0.1:{}","listen_dns":"172.24.0.1:{}"}}"#,
                fallback.tcp, fallback.dns
            ),
        )
        .unwrap();
        host.calls.lock().unwrap().clear();
        assert!(egress.stop_proxy_egress(target_id, None).await.unwrap());
        let bridge_calls = host.calls.lock().unwrap().clone();
        assert!(
            bridge_calls
                .iter()
                .any(|args| args.iter().any(|a| a == "-D")
                    && args.iter().any(|a| a == "INPUT")
                    && args
                        .windows(2)
                        .any(|w| w[0] == "-i" && w[1] == target_bridge)),
            "target bridge rule must be deleted via -S INPUT inspection: {bridge_calls:?}"
        );
        assert!(
            bridge_calls.iter().all(|args| !args
                .windows(2)
                .any(|w| w[0] == "-i" && w[1] == other_bridge)),
            "other bridge rule must never be deleted: {bridge_calls:?}"
        );
        host.input_rules_stdout.lock().unwrap().clear();

        // Remove the colliding proxy's config -> fallback no longer collides, INPUT rules deleted.
        std::fs::remove_dir_all(&other_dir).unwrap();
        host.calls.lock().unwrap().clear();
        assert!(egress.stop_proxy_egress(target_id, None).await.unwrap());
        let calls2 = host.calls.lock().unwrap().clone();
        assert!(
            calls2
                .iter()
                .any(|args| args.iter().any(|a| a == "-D") && args.iter().any(|a| a == "INPUT")),
            "INPUT port deletions should run when no collision exists: {calls2:?}"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn egress_lifecycle_lock_serializes_concurrent_stop_calls() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct ConcurrencyProbeHostNet {
            active: AtomicUsize,
            max_seen: AtomicUsize,
        }
        impl HostNet for ConcurrencyProbeHostNet {
            async fn iptables(&self, _args: &[String]) -> CmdOut {
                let cur = self.active.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_seen.fetch_max(cur, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(10)).await;
                self.active.fetch_sub(1, Ordering::SeqCst);
                CmdOut::ok("")
            }
            async fn ip(&self, _args: &[String]) -> CmdOut {
                CmdOut::ok("")
            }
        }

        let tmp = std::env::temp_dir().join(format!(
            "vm2-egress-lock-{}",
            crate::util::random_hex(6).unwrap()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let root = tmp.to_string_lossy().to_string();
        let docker = DummyDocker::default();
        let host = ConcurrencyProbeHostNet {
            active: AtomicUsize::new(0),
            max_seen: AtomicUsize::new(0),
        };
        let procs = DummyProcs;
        let egress = Egress {
            docker: &docker,
            host: &host,
            procs: &procs,
            project_root: &root,
            pool_config: None,
            runtime: Runtime::Process,
            bin: "/bin/true",
            internal_probe_env: false,
            host_root: &root,
            platform: "",
            self_container: "vm2api",
            poll: Duration::ZERO,
        };

        let (r1, r2) = tokio::join!(
            egress.stop_proxy_egress("px-lock-a", None),
            egress.stop_proxy_egress("px-lock-b", None),
        );
        assert!(r1.unwrap());
        assert!(r2.unwrap());
        assert_eq!(
            host.max_seen.load(Ordering::SeqCst),
            1,
            "egress lifecycle mutex must serialize concurrent egress operations"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
