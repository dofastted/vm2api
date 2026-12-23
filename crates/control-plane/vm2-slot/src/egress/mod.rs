//! Slot exits on the host: networks, bridges, iptables chains and the
//! kin-proxy helper of each exit (S5) — ports of `vm/egress.mjs`,
//! `vm/shared-egress.mjs`, `vm/subnet-pool.mjs`, `vm/egress-residue.mjs`,
//! `vm/egress-reprovision.mjs` and `vm/egress-maintenance.mjs`.
//!
//! | Node | here |
//! |---|---|
//! | names, port hash (`egress.mjs:206-349`) | [`crate::naming`] (already golden-tested) |
//! | `iptablesPlan` / `sharedIptablesPlan` / `applyIptables` / `removeIptables` | [`iptables`] |
//! | subnet pool (`subnet-pool.mjs`) | [`subnet`] |
//! | DNS, `translatePanelPoolConfig`, `translateProxyRowMetadata`, `egressConfigFor` | [`config`] |
//! | helper container spec, inspect, cmdline ownership, port pairs, reuse decision | [`helper`] |
//! | `ensureEgressNetwork`, `startProxyEgress`, `stopProxyEgress`, `runExclusiveProxyEgress`, claim at startup | [`ops`] |
//! | shared bridge (`shared-egress.mjs`, shared claims) | [`shared`] |
//! | residue scan / cleanup plan, maintenance gates | [`residue`] |
//! | reprovision plan, topology fingerprint | [`reprovision`] |
//!
//! **Execution is behind traits** so every command sequence can be recorded
//! and compared with Node: Docker goes through slotdrv's
//! [`DockerApi`](crate::docker_api::DockerApi) plus the network/helper
//! operations it lacks ([`EgressDocker`]); `iptables`/`ip` through
//! [`HostNet`]; `/proc`, listeners, spawning and signals through
//! [`HostProcs`]. Nothing here runs a real command.
//!
//! **Exit invariant:** this layer never decides which proxy a slot uses. It
//! builds and tears down the plumbing of the proxy id it is handed; the
//! choice of id lives in [`crate::exit`] / [`crate::exit_control`].

pub mod config;
pub mod helper;
pub mod iptables;
pub mod ops;
pub mod reprovision;
pub mod residue;
pub mod shared;
pub mod subnet;

use std::future::Future;

use crate::docker_api::{DockerApi, DockerError};

/// Result of one host command (`sh()`'s `{ ok, stdout, stderr }`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CmdOut {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

impl CmdOut {
    pub fn ok(stdout: impl Into<String>) -> Self {
        Self {
            ok: true,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    pub fn fail(stderr: impl Into<String>) -> Self {
        Self {
            ok: false,
            stdout: String::new(),
            stderr: stderr.into(),
        }
    }
}

pub(crate) fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| (*s).to_string()).collect()
}

/// `iptables` and `ip` on the host (Node: `execFileSync` with 8 s timeouts).
pub trait HostNet: Send + Sync {
    /// `iptables <args>`.
    fn iptables(&self, args: &[String]) -> impl Future<Output = CmdOut> + Send;
    /// `ip <args>`.
    fn ip(&self, args: &[String]) -> impl Future<Output = CmdOut> + Send;
}

/// `docker network create` request (`ensureEgressNetwork`, `ensureLocalProxyEgress`,
/// `ensureSharedEgressNetwork`, reprovision `createNetworkArgs`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkCreate {
    pub name: String,
    /// `None` = no `--subnet` (daemon pool fallback).
    pub subnet: Option<String>,
    pub gateway: Option<String>,
    /// `com.docker.network.bridge.name`.
    pub bridge: Option<String>,
    pub masquerade: bool,
    /// `kin.egress.vm` label (reprovision only).
    pub vm_label: Option<String>,
}

impl NetworkCreate {
    /// The `docker network create …` argv Node passes (without `docker`).
    pub fn to_cli_argv(&self) -> Vec<String> {
        let mut a = args(&["network", "create", "--ipv6=false"]);
        if let Some(s) = &self.subnet {
            a.push("--subnet".into());
            a.push(s.clone());
        }
        if let Some(g) = self.gateway.as_ref().filter(|g| !g.is_empty()) {
            a.push("--gateway".into());
            a.push(g.clone());
        }
        if let Some(b) = self.bridge.as_ref().filter(|b| !b.is_empty()) {
            a.push("--opt".into());
            a.push(format!("com.docker.network.bridge.name={b}"));
        }
        a.push("--opt".into());
        a.push(format!(
            "com.docker.network.bridge.enable_ip_masquerade={}",
            self.masquerade
        ));
        a.push("--opt".into());
        a.push("com.docker.network.bridge.enable_icc=false".into());
        if let Some(vm) = self.vm_label.as_ref().filter(|v| !v.is_empty()) {
            a.push("--label".into());
            a.push(format!("kin.egress.vm={vm}"));
        }
        a.push(self.name.clone());
        a
    }
}

/// One network as `docker network inspect` shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NetworkView {
    pub id: String,
    pub name: String,
    /// IPAM entries in order (`subnet`, `gateway`), IPv4 and IPv6 alike.
    pub ipam: Vec<(String, String)>,
    /// `com.docker.network.bridge.name` option.
    pub bridge: String,
    /// `com.docker.network.bridge.enable_ip_masquerade` option (`"true"`/`"false"`/`""`).
    pub masquerade: String,
    /// `kin.egress.vm` / `kin.egress.proxy` labels.
    pub label_vm: String,
    pub label_proxy: String,
    /// Attached endpoints: container name → IPv4 address (with prefix, as Docker reports).
    pub containers: Vec<(String, String)>,
}

/// State of a helper container (`EGRESS_INSPECT_FORMAT`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EgressContainerState {
    pub running: bool,
    pub restarting: bool,
    pub pid: u32,
    /// Labels `kin.egress.cfg` / `kin.egress.bin` / `kin.egress.reload`.
    pub digest: String,
    pub bin: String,
    pub reload: String,
}

/// One row of `docker ps -a` as the residue scan reads it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContainerRow {
    pub name: String,
    pub label_egress: String,
    pub label_proxy: String,
    pub label_vm: String,
    pub state: String,
}

/// Network and helper operations the exit layer needs beyond [`DockerApi`].
/// The Engine API client implements both; tests use a recording fake.
pub trait EgressDocker: DockerApi {
    /// `docker network inspect <name>`; `Ok(None)` = 404.
    fn network_inspect(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<Option<NetworkView>, DockerError>> + Send;
    /// Every network's IPAM subnets (`collectTakenSubnets`' docker half).
    fn network_subnets(&self) -> impl Future<Output = Result<Vec<String>, DockerError>> + Send;
    /// Names of every network (`docker network ls`).
    fn network_names(&self) -> impl Future<Output = Result<Vec<String>, DockerError>> + Send;
    /// Listed network identities `(id, name)` (`docker network ls`, `P1-2`).
    fn network_entries(
        &self,
    ) -> impl Future<Output = Result<Vec<(String, String)>, DockerError>> + Send {
        async move {
            let names = self.network_names().await?;
            Ok(names.into_iter().map(|n| (String::new(), n)).collect())
        }
    }
    /// `docker network create`; a 409 "already exists" is reported as `Ok(false)`.
    fn network_create(
        &self,
        req: &NetworkCreate,
    ) -> impl Future<Output = Result<bool, DockerError>> + Send;
    fn network_remove(&self, name: &str) -> impl Future<Output = Result<(), DockerError>> + Send;
    fn network_connect(
        &self,
        network: &str,
        container: &str,
    ) -> impl Future<Output = Result<(), DockerError>> + Send;
    /// Helper container state; `Ok(None)` = 404.
    fn egress_container(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<Option<EgressContainerState>, DockerError>> + Send;
    /// `docker run` of a helper container from its argv ([`helper::EgressContainerSpec::args`]).
    fn run_egress_container(
        &self,
        argv: &[String],
    ) -> impl Future<Output = Result<(), DockerError>> + Send;
    /// `docker kill --signal <sig> <name>`.
    fn kill(
        &self,
        name: &str,
        signal: &str,
    ) -> impl Future<Output = Result<(), DockerError>> + Send;
    /// Image of the control-plane container (`docker inspect -f {{.Image}} <name>`).
    fn container_image(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<Option<String>, DockerError>> + Send;
    /// `docker ps -a` rows with the egress labels.
    fn container_rows(&self)
    -> impl Future<Output = Result<Vec<ContainerRow>, DockerError>> + Send;
}

/// Host process facts and actions of the `process` helper runtime (Node reads
/// `/proc`, runs `ss`, spawns detached children and signals them).
pub trait HostProcs: Send + Sync {
    /// `kill(pid, 0)` succeeds (or EPERM).
    fn alive(&self, pid: u32) -> bool;
    /// `/proc/<pid>/cmdline` (NUL-separated), `""` when unreadable.
    fn cmdline(&self, pid: u32) -> String;
    /// `readlink /proc/<pid>/exe`, `""` when unreadable.
    fn exe(&self, pid: u32) -> String;
    /// PIDs whose cmdline mentions kin-egress / kin-proxy.
    fn egress_pids(&self) -> Vec<u32>;
    /// Owner of a LISTEN socket on `port` (`ss -ltnp`), 0 when none.
    fn listener_pid(&self, port: u32) -> u32;
    /// Is `host:port` (or a wildcard) listening, owned by `owner_pid` when non-zero.
    /// `None` = the probe itself is unavailable.
    fn listening(&self, host: &str, port: u32, owner_pid: u32) -> Option<bool>;
    /// Spawn `bin -config <cfg>` detached (stdout/stderr to `egress.log`); returns its pid.
    fn spawn_helper(&self, bin: &str, cfg_path: &str) -> Result<u32, String>;
    /// Send a signal (`TERM`, `KILL`, `HUP`); false when it could not be delivered.
    fn signal(&self, pid: u32, signal: &str) -> bool;
}

/// Serialises egress work: one sequence per exit key at a time (Node
/// `runExclusiveProxyEgress`), plus one global lane for host network
/// mutations, which Node got for free from its single thread (two exits'
/// `iptables -C`/`-I` pairs never interleaved).
#[derive(Default)]
pub struct NetOps {
    keys: tokio::sync::Mutex<
        std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>,
    >,
    host: tokio::sync::Mutex<()>,
}

impl NetOps {
    pub fn new() -> Self {
        Self::default()
    }

    /// Run `f` while holding the key's lane (`egressRunDir(projectRoot, proxyId)`).
    pub async fn exclusive<T, F: Future<Output = T>>(&self, key: &str, f: F) -> T {
        let lane = {
            let mut keys = self.keys.lock().await;
            keys.entry(key.to_string()).or_default().clone()
        };
        let _guard = lane.lock().await;
        f.await
    }

    /// The global host-network lane (iptables / network create / remove).
    pub async fn host_lane(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.host.lock().await
    }
}
