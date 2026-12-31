//! This layer never selects a slot's proxy; it only manages plumbing for the proxy id passed in.

pub mod config;
pub mod helper;
pub mod iptables;
pub mod ops;
pub mod residue;
pub mod shared;
pub mod subnet;

use std::future::Future;

use crate::docker_api::{DockerApi, DockerError};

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

pub trait HostNet: Send + Sync {
    fn iptables(&self, args: &[String]) -> impl Future<Output = CmdOut> + Send;
    fn ip(&self, args: &[String]) -> impl Future<Output = CmdOut> + Send;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkCreate {
    pub name: String,
    pub subnet: Option<String>,
    pub gateway: Option<String>,
    pub bridge: Option<String>,
    pub masquerade: bool,
    pub vm_label: Option<String>,
}

impl NetworkCreate {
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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NetworkView {
    pub id: String,
    pub name: String,
    pub ipam: Vec<(String, String)>,
    pub bridge: String,
    pub masquerade: String,
    pub label_vm: String,
    pub label_proxy: String,
    pub containers: Vec<(String, String)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EgressContainerState {
    pub running: bool,
    pub restarting: bool,
    pub pid: u32,
    pub digest: String,
    pub bin: String,
    pub reload: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContainerRow {
    pub name: String,
    pub label_egress: String,
    pub label_proxy: String,
    pub label_vm: String,
    pub state: String,
}

pub trait EgressDocker: DockerApi {
    fn network_inspect(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<Option<NetworkView>, DockerError>> + Send;
    fn network_subnets(&self) -> impl Future<Output = Result<Vec<String>, DockerError>> + Send;
    fn network_names(&self) -> impl Future<Output = Result<Vec<String>, DockerError>> + Send;
    fn network_entries(
        &self,
    ) -> impl Future<Output = Result<Vec<(String, String)>, DockerError>> + Send {
        async move {
            let names = self.network_names().await?;
            Ok(names.into_iter().map(|n| (String::new(), n)).collect())
        }
    }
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
    fn egress_container(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<Option<EgressContainerState>, DockerError>> + Send;
    fn run_egress_container(
        &self,
        argv: &[String],
    ) -> impl Future<Output = Result<(), DockerError>> + Send;
    fn kill(
        &self,
        name: &str,
        signal: &str,
    ) -> impl Future<Output = Result<(), DockerError>> + Send;
    fn container_image(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<Option<String>, DockerError>> + Send;
    fn container_rows(&self)
    -> impl Future<Output = Result<Vec<ContainerRow>, DockerError>> + Send;
}

pub trait HostProcs: Send + Sync {
    fn alive(&self, pid: u32) -> bool;
    fn cmdline(&self, pid: u32) -> String;
    fn exe(&self, pid: u32) -> String;
    fn egress_pids(&self) -> Vec<u32>;
    fn listener_pid(&self, port: u32) -> u32;
    /// `None` means the probe itself is unavailable.
    fn listening(&self, host: &str, port: u32, owner_pid: u32) -> Option<bool>;
    fn spawn_helper(&self, bin: &str, cfg_path: &str) -> Result<u32, String>;
    fn signal(&self, pid: u32, signal: &str) -> bool;
}

#[derive(Default)]
pub struct NetOps {
    keys: tokio::sync::Mutex<
        std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>,
    >,
}

impl NetOps {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn exclusive<T, F: Future<Output = T>>(&self, key: &str, f: F) -> T {
        let lane = {
            let mut keys = self.keys.lock().await;
            keys.entry(key.to_string()).or_default().clone()
        };
        let _guard = lane.lock().await;
        f.await
    }
}
