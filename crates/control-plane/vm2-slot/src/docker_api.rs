//! The Docker Engine operations the slot driver needs (S3/S4 execution layer).
//!
//! The trait and an in-memory fake live here; the Engine API client on the
//! daemon's Unix socket is [`crate::docker_engine::Engine`] (cluster nodes plug
//! an SSH streamlocal [`crate::docker_engine::DockerConnector`] into the same
//! client). Error semantics are the contract that matters:
//! [`DockerError::NotFound`] is an Engine **404** and nothing else — a daemon
//! that cannot be reached is [`DockerError::Unreachable`], never "gone"
//! (teardown confirmation, CRAG seat reclaim and the recycle bin depend on it).

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;

use crate::jscompat_local::json::JsValue;
use crate::naming::InspectInfo;
use crate::recreate::InspectedContainer;
use crate::spec::ContainerSpec;

/// Engine API failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DockerError {
    /// HTTP 404: no such container / image / network.
    #[error("not found")]
    NotFound,
    /// The daemon could not be reached (socket missing, refused, timeout, SSH down).
    #[error("docker unreachable: {0}")]
    Unreachable(String),
    /// Any other Engine answer.
    #[error("docker error {status}: {message}")]
    Api { status: u16, message: String },
}

/// `GET /containers/{id}/json`, reduced to what the slot layer reads.
#[derive(Clone, Debug, PartialEq)]
pub struct ContainerDetails {
    /// Full 64-hex container ID.
    pub id: String,
    pub inspected: InspectedContainer,
}

/// `POST /containers/{id}/update` fields the slot layer changes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpdateRequest {
    /// `RestartPolicy.Name` (`no` / `unless-stopped`).
    pub restart_policy: Option<String>,
    /// `Memory` / `MemorySwap` in bytes (Docker slot online memory raise).
    pub memory_bytes: Option<i64>,
    pub memory_swap_bytes: Option<i64>,
}

/// `POST /containers/{id}/exec` + start (attached).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExecRequest {
    pub cmd: Vec<String>,
    /// Empty = image default (KVM runners: `kin-guest-exec` takes `-u`).
    pub user: String,
    pub env: Vec<String>,
    pub workdir: Option<String>,
    pub tty: bool,
    pub stdin: Option<Vec<u8>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExecOutput {
    pub exit_code: i64,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// One Docker network (`GET /networks`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkInfo {
    pub id: String,
    pub name: String,
    pub driver: String,
}

/// Engine operations on one host.
pub trait DockerApi: Send + Sync {
    fn inspect(
        &self,
        name_or_id: &str,
    ) -> impl Future<Output = Result<ContainerDetails, DockerError>> + Send;
    /// `POST /containers/create` + returns the new ID (does not start).
    fn create(
        &self,
        spec: &ContainerSpec,
    ) -> impl Future<Output = Result<String, DockerError>> + Send;
    fn start(&self, id: &str) -> impl Future<Output = Result<(), DockerError>> + Send;
    fn stop(
        &self,
        id: &str,
        timeout_secs: u32,
    ) -> impl Future<Output = Result<(), DockerError>> + Send;
    fn remove(&self, id: &str, force: bool)
    -> impl Future<Output = Result<(), DockerError>> + Send;
    fn exec(
        &self,
        id: &str,
        req: &ExecRequest,
    ) -> impl Future<Output = Result<ExecOutput, DockerError>> + Send;
    fn update(
        &self,
        id: &str,
        req: &UpdateRequest,
    ) -> impl Future<Output = Result<(), DockerError>> + Send;
    /// Local image ID of a reference (`resolveLocalImageId`); `Ok(None)` = 404.
    fn image_id(
        &self,
        reference: &str,
    ) -> impl Future<Output = Result<Option<String>, DockerError>> + Send;
    fn networks(&self) -> impl Future<Output = Result<Vec<NetworkInfo>, DockerError>> + Send;
}

// ---------------------------------------------------------------------------
// In-memory fake (tests of this crate and of the driver packages)

/// A container held by [`MemoryDocker`].
#[derive(Clone, Debug, PartialEq)]
pub struct FakeContainer {
    pub id: String,
    pub info: InspectInfo,
    pub env: Vec<String>,
    pub mounts: JsValue,
    pub spec: Option<ContainerSpec>,
}

/// Failure injection for [`MemoryDocker`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Faults {
    /// Every call fails with `Unreachable`.
    pub daemon_down: bool,
    /// `remove` fails with this status (the container stays).
    pub remove_fails: Option<u16>,
    /// `remove` succeeds but the container is still there afterwards.
    pub remove_ignored: bool,
    /// The daemon goes down right after the first successful `remove`.
    pub down_after_remove: bool,
    /// `stop` fails with this status.
    pub stop_fails: Option<u16>,
}

/// An in-memory Docker daemon. Records every call as a short string.
#[derive(Debug, Default)]
pub struct MemoryDocker {
    state: Mutex<MemoryState>,
}

#[derive(Debug, Default)]
struct MemoryState {
    containers: BTreeMap<String, FakeContainer>,
    images: BTreeMap<String, String>,
    networks: Vec<NetworkInfo>,
    faults: Faults,
    calls: Vec<String>,
    next_id: u64,
}

impl MemoryDocker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_container(&self, name: &str, c: FakeContainer) {
        self.state
            .lock()
            .unwrap()
            .containers
            .insert(name.to_string(), c);
    }

    pub fn add_image(&self, reference: &str, id: &str) {
        self.state
            .lock()
            .unwrap()
            .images
            .insert(reference.to_string(), id.to_string());
    }

    pub fn add_network(&self, n: NetworkInfo) {
        self.state.lock().unwrap().networks.push(n);
    }

    pub fn set_faults(&self, f: Faults) {
        self.state.lock().unwrap().faults = f;
    }

    pub fn calls(&self) -> Vec<String> {
        self.state.lock().unwrap().calls.clone()
    }

    pub fn container(&self, name: &str) -> Option<FakeContainer> {
        self.state.lock().unwrap().containers.get(name).cloned()
    }

    fn with<T>(
        &self,
        call: String,
        f: impl FnOnce(&mut MemoryState) -> Result<T, DockerError>,
    ) -> Result<T, DockerError> {
        let mut s = self.state.lock().unwrap();
        s.calls.push(call);
        if s.faults.daemon_down {
            return Err(DockerError::Unreachable(
                "connect: no such file or directory".into(),
            ));
        }
        f(&mut s)
    }
}

fn find_key(s: &MemoryState, name_or_id: &str) -> Option<String> {
    if s.containers.contains_key(name_or_id) {
        return Some(name_or_id.to_string());
    }
    s.containers
        .iter()
        .find(|(_, c)| c.id == name_or_id)
        .map(|(k, _)| k.clone())
}

impl DockerApi for MemoryDocker {
    async fn inspect(&self, name_or_id: &str) -> Result<ContainerDetails, DockerError> {
        self.with(format!("inspect {name_or_id}"), |s| {
            let key = find_key(s, name_or_id).ok_or(DockerError::NotFound)?;
            let c = &s.containers[&key];
            Ok(ContainerDetails {
                id: c.id.clone(),
                inspected: InspectedContainer {
                    info: c.info.clone(),
                    env: Some(c.env.clone()),
                    mounts: Some(c.mounts.clone()),
                },
            })
        })
    }

    async fn create(&self, spec: &ContainerSpec) -> Result<String, DockerError> {
        let name = spec.name().to_string();
        self.with(format!("create {name}"), |s| {
            if s.containers.contains_key(&name) {
                return Err(DockerError::Api {
                    status: 409,
                    message: format!("Conflict. The container name \"/{name}\" is already in use"),
                });
            }
            s.next_id += 1;
            let id = format!("{:064x}", s.next_id);
            let info = InspectInfo {
                name: name.clone(),
                running: false,
                restarting: false,
                pid: 0.0,
                ip: None,
                network_mode: Some(spec.network().to_string()).filter(|n| !n.is_empty()),
                started_at: None,
                image: Some(spec.image.image.clone()),
                image_id: s
                    .images
                    .get(&spec.image.image)
                    .cloned()
                    .or_else(|| Some(spec.image.image.clone())),
                hostname: None,
                runtime: spec
                    .labels()
                    .iter()
                    .find(|(k, _)| *k == "kin.vm.runtime")
                    .map(|(_, v)| v.to_string()),
                role: spec
                    .labels()
                    .iter()
                    .find(|(k, _)| *k == "kin.vm.role")
                    .map(|(_, v)| v.to_string()),
                restart_policy: None,
                security_opts: JsValue::Array(Vec::new()),
                init: spec.args.contains(&crate::spec::RunArg::Init),
            };
            let env = spec.env().iter().map(|e| e.to_string()).collect();
            s.containers.insert(
                name,
                FakeContainer {
                    id: id.clone(),
                    info,
                    env,
                    mounts: JsValue::Array(Vec::new()),
                    spec: Some(spec.clone()),
                },
            );
            Ok(id)
        })
    }

    async fn start(&self, id: &str) -> Result<(), DockerError> {
        self.with(format!("start {id}"), |s| {
            let key = find_key(s, id).ok_or(DockerError::NotFound)?;
            let c = s.containers.get_mut(&key).expect("present");
            c.info.running = true;
            c.info.pid = 4242.0;
            Ok(())
        })
    }

    async fn stop(&self, id: &str, timeout_secs: u32) -> Result<(), DockerError> {
        self.with(format!("stop -t {timeout_secs} {id}"), |s| {
            if let Some(status) = s.faults.stop_fails {
                return Err(DockerError::Api {
                    status,
                    message: "stop failed".into(),
                });
            }
            let key = find_key(s, id).ok_or(DockerError::NotFound)?;
            let c = s.containers.get_mut(&key).expect("present");
            c.info.running = false;
            c.info.restarting = false;
            c.info.pid = 0.0;
            Ok(())
        })
    }

    async fn remove(&self, id: &str, force: bool) -> Result<(), DockerError> {
        self.with(format!("rm{} {id}", if force { " -f" } else { "" }), |s| {
            if let Some(status) = s.faults.remove_fails {
                return Err(DockerError::Api {
                    status,
                    message: "removal failed".into(),
                });
            }
            let Some(key) = find_key(s, id) else {
                return Err(DockerError::NotFound);
            };
            if !s.faults.remove_ignored {
                s.containers.remove(&key);
            }
            if s.faults.down_after_remove {
                s.faults.daemon_down = true;
            }
            Ok(())
        })
    }

    async fn exec(&self, id: &str, req: &ExecRequest) -> Result<ExecOutput, DockerError> {
        self.with(format!("exec {id} {}", req.cmd.join(" ")), |s| {
            find_key(s, id).ok_or(DockerError::NotFound)?;
            Ok(ExecOutput::default())
        })
    }

    async fn update(&self, id: &str, req: &UpdateRequest) -> Result<(), DockerError> {
        let what = req
            .restart_policy
            .clone()
            .map(|p| format!(" --restart {p}"))
            .unwrap_or_default();
        self.with(format!("update{what} {id}"), |s| {
            let key = find_key(s, id).ok_or(DockerError::NotFound)?;
            if let Some(p) = &req.restart_policy {
                s.containers
                    .get_mut(&key)
                    .expect("present")
                    .info
                    .restart_policy = Some(p.clone());
            }
            Ok(())
        })
    }

    async fn image_id(&self, reference: &str) -> Result<Option<String>, DockerError> {
        self.with(format!("image inspect {reference}"), |s| {
            Ok(s.images.get(reference).cloned())
        })
    }

    async fn networks(&self) -> Result<Vec<NetworkInfo>, DockerError> {
        self.with("networks".to_string(), |s| Ok(s.networks.clone()))
    }
}
