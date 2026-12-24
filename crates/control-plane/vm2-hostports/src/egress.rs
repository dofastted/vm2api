//! The exit executor (I1b-02): the production backends of vm2-slot's `egress::ops` traits and the
//! one entry vm2d's start path and proxy routes call.
//!
//! | vm2-slot trait | here | Node |
//! |---|---|---|
//! | `EgressDocker` (+ `DockerApi`) | [`EngineEgressDocker`] over the Engine API client | `docker network …`, `docker inspect -f`, `docker run/kill/rm` (egress.mjs `docker()`) |
//! | `HostNet` | [`SystemHostNet`] (`iptables` / `ip`, 8 s, `KIN_EGRESS_CMD_PREFIX`) | egress.mjs:477-483 |
//! | `HostProcs` | [`SystemHostProcs`] (`/proc`, `ss`, detached spawn, signals) | egress.mjs:576-690, 2238-2345 |
//! | `ensureProxyEgress` / `stopProxyEgress` per exit | [`EgressExec`] | egress.mjs:2414, 2866 |
//!
//! **Exit invariant.** [`EgressExec::ensure_for_vm`] builds the plumbing of the exit recorded on
//! the slot (`vm.proxy.id`) and of nothing else: it never asks the pool for another row, never
//! writes the record's `proxy`, never touches another exit's network / chain / helper. A blocked
//! (IPv6-off) or missing exit is refused with Node's text; there is no host / bridge fallback.
//! Shared-mode slots (`runtime.egress_mode === 'shared'`, Node `ensureSharedEgressForVm`) are only
//! checked (their network must exist) — no production slot runs shared egress (DIFFERENCES H-13).

pub mod replace;

use crate::BoxFut;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use vm2_slot::docker_api::{
    ContainerDetails, DockerApi, DockerError, ExecOutput, ExecRequest, NetworkInfo, UpdateRequest,
};
use vm2_slot::docker_engine::{Engine, EngineError, Missing, UnixConnector};
use vm2_slot::egress::ops::{Egress, Runtime};
use vm2_slot::egress::{
    CmdOut, ContainerRow, EgressContainerState, EgressDocker, HostNet, HostProcs, NetOps,
    NetworkCreate, NetworkView,
};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::from_serde;
use vm2_slot::spec::ContainerSpec;

// ------------------------------------------------------------------------------------ Docker

/// `EgressDocker` over the Engine API (the same daemon the slots run on).
pub struct EngineEgressDocker(pub Arc<Engine<UnixConnector>>);

fn docker_err(e: EngineError, what: Missing) -> DockerError {
    e.into_docker(what)
}

fn s(v: Option<&JsValue>) -> String {
    match v {
        Some(JsValue::String(x)) => x.clone(),
        Some(JsValue::Null) | None => String::new(),
        Some(o) => o.to_js_string(),
    }
}

impl DockerApi for EngineEgressDocker {
    async fn inspect(&self, name_or_id: &str) -> Result<ContainerDetails, DockerError> {
        self.0.inspect(name_or_id).await
    }
    async fn create(&self, spec: &ContainerSpec) -> Result<String, DockerError> {
        self.0.create(spec).await
    }
    async fn start(&self, id: &str) -> Result<(), DockerError> {
        DockerApi::start(&*self.0, id).await
    }
    async fn stop(&self, id: &str, timeout_secs: u32) -> Result<(), DockerError> {
        DockerApi::stop(&*self.0, id, timeout_secs).await
    }
    async fn remove(&self, id: &str, force: bool) -> Result<(), DockerError> {
        DockerApi::remove(&*self.0, id, force).await
    }
    async fn exec(&self, id: &str, req: &ExecRequest) -> Result<ExecOutput, DockerError> {
        DockerApi::exec(&*self.0, id, req).await
    }
    async fn update(&self, id: &str, req: &UpdateRequest) -> Result<(), DockerError> {
        DockerApi::update(&*self.0, id, req).await
    }
    async fn image_id(&self, reference: &str) -> Result<Option<String>, DockerError> {
        self.0.image_id(reference).await
    }
    async fn networks(&self) -> Result<Vec<NetworkInfo>, DockerError> {
        self.0.networks().await
    }
}

/// A network document as `NetworkView` (IPAM in order, bridge / masquerade options, labels,
/// attached endpoints).
pub fn network_view(doc: &JsValue) -> NetworkView {
    let ipam = doc
        .get("IPAM")
        .and_then(|i| i.get("Config"))
        .and_then(JsValue::as_array)
        .map(|a| {
            a.iter()
                .map(|c| (s(c.get("Subnet")), s(c.get("Gateway"))))
                .collect()
        })
        .unwrap_or_default();
    let opt = |k: &str| s(doc.get("Options").and_then(|o| o.get(k)));
    let label = |k: &str| s(doc.get("Labels").and_then(|o| o.get(k)));
    let containers = doc
        .get("Containers")
        .and_then(JsValue::as_object)
        .map(|m| {
            m.iter()
                .map(|(_, c)| (s(c.get("Name")), s(c.get("IPv4Address"))))
                .collect()
        })
        .unwrap_or_default();
    NetworkView {
        id: s(doc.get("Id")),
        name: s(doc.get("Name")),
        ipam,
        bridge: opt("com.docker.network.bridge.name"),
        masquerade: opt("com.docker.network.bridge.enable_ip_masquerade"),
        label_vm: label("kin.egress.vm"),
        label_proxy: label("kin.egress.proxy"),
        containers,
    }
}

/// The Engine body of `docker network create` ([`NetworkCreate::to_cli_argv`]'s flags).
pub fn network_create_body(req: &NetworkCreate) -> Value {
    let mut opts = serde_json::Map::new();
    if let Some(b) = req.bridge.as_ref().filter(|b| !b.is_empty()) {
        opts.insert("com.docker.network.bridge.name".into(), json!(b));
    }
    opts.insert(
        "com.docker.network.bridge.enable_ip_masquerade".into(),
        json!(req.masquerade.to_string()),
    );
    opts.insert(
        "com.docker.network.bridge.enable_icc".into(),
        json!("false"),
    );
    let mut body = json!({
        "Name": req.name,
        "Driver": "bridge",
        "CheckDuplicate": true,
        "EnableIPv6": false,
        "Options": opts,
    });
    if let Some(sub) = &req.subnet {
        let mut cfg = json!({ "Subnet": sub });
        if let Some(g) = req.gateway.as_ref().filter(|g| !g.is_empty()) {
            cfg["Gateway"] = json!(g);
        }
        body["IPAM"] = json!({ "Driver": "default", "Config": [cfg] });
    }
    if let Some(vm) = req.vm_label.as_ref().filter(|v| !v.is_empty()) {
        body["Labels"] = json!({ "kin.egress.vm": vm });
    }
    body
}

impl EgressDocker for EngineEgressDocker {
    async fn network_inspect(&self, name: &str) -> Result<Option<NetworkView>, DockerError> {
        match self.0.inspect_network(name).await {
            Ok(Some(doc)) => {
                let driver = s(doc.get("Driver"));
                let view = network_view(&doc);
                if view.id.trim().is_empty()
                    || view.name.trim().is_empty()
                    || driver.trim().is_empty()
                {
                    return Err(DockerError::Api {
                        status: 502,
                        message: format!(
                            "malformed network inspect for {name}: missing Id, Name, or Driver"
                        ),
                    });
                }
                if view.name != name && view.id != name {
                    return Err(DockerError::Api {
                        status: 502,
                        message: format!(
                            "mismatched network inspect for {name}: got Id={}, Name={}",
                            view.id, view.name
                        ),
                    });
                }
                Ok(Some(view))
            }
            Ok(None) => Ok(None),
            Err(e) => Err(docker_err(e, Missing::Network)),
        }
    }
    async fn network_subnets(&self) -> Result<Vec<String>, DockerError> {
        // `dockerNetworkSubnets` (subnet-pool.mjs:192): `network ls --format {{.ID}}`, then
        // `network inspect` of every id (an unreadable one is skipped, like a failed batch).
        let rows = self
            .0
            .list_networks()
            .await
            .map_err(|e| docker_err(e, Missing::Network))?;
        let mut out = Vec::new();
        for id in rows
            .iter()
            .map(|n| s(n.get("Id")))
            .filter(|i| !i.is_empty())
        {
            if let Ok(Some(doc)) = self.0.inspect_network(&id).await {
                out.extend(
                    network_view(&doc)
                        .ipam
                        .into_iter()
                        .map(|(sub, _)| sub)
                        .filter(|x| !x.is_empty()),
                );
            }
        }
        Ok(out)
    }
    async fn network_names(&self) -> Result<Vec<String>, DockerError> {
        let entries = self.network_entries().await?;
        Ok(entries.into_iter().map(|(_, name)| name).collect())
    }
    async fn network_entries(&self) -> Result<Vec<(String, String)>, DockerError> {
        let rows = self
            .0
            .list_networks()
            .await
            .map_err(|e| docker_err(e, Missing::Network))?;
        let mut out = Vec::with_capacity(rows.len());
        for n in &rows {
            let id = s(n.get("Id"));
            let name = s(n.get("Name"));
            if id.trim().is_empty() || name.trim().is_empty() {
                return Err(DockerError::Api {
                    status: 502,
                    message: "malformed network list: entry missing non-empty Id or Name".into(),
                });
            }
            out.push((id, name));
        }
        Ok(out)
    }
    async fn network_create(&self, req: &NetworkCreate) -> Result<bool, DockerError> {
        let body = from_serde(&network_create_body(req));
        let res = self
            .0
            .request(
                "POST",
                "/networks/create",
                Some(&body),
                Duration::from_secs(30),
            )
            .await
            .map_err(|e| docker_err(e, Missing::Network))?;
        match res.status {
            201 => Ok(true),
            409 => Ok(false),
            status => Err(DockerError::Api {
                status,
                // The docker CLI's stderr for a daemon error (what Node reports).
                message: format!(
                    "Error response from daemon: {}",
                    res.json()
                        .and_then(|j| j.get("message").map(JsValue::to_js_string))
                        .unwrap_or_else(|| String::from_utf8_lossy(&res.body).trim().to_owned())
                ),
            }),
        }
    }
    async fn network_remove(&self, name: &str) -> Result<(), DockerError> {
        use vm2_slot::docker_engine::NetworkDeleteOutcome;
        match self
            .0
            .remove_network_strict(name)
            .await
            .map_err(|e| docker_err(e, Missing::Network))?
        {
            NetworkDeleteOutcome::Removed | NetworkDeleteOutcome::NotFound => Ok(()),
            NetworkDeleteOutcome::InUseOrForbidden(status) => Err(DockerError::Api {
                status,
                message: "network deletion refused".into(),
            }),
        }
    }
    async fn network_connect(&self, network: &str, container: &str) -> Result<(), DockerError> {
        self.0
            .connect_network(network, container, &JsValue::Object(JsObject::new()))
            .await
            .map_err(|e| docker_err(e, Missing::Network))
    }
    async fn egress_container(
        &self,
        name: &str,
    ) -> Result<Option<EgressContainerState>, DockerError> {
        match self.0.inspect_container(name).await {
            Ok(None) => Ok(None),
            Ok(Some(doc)) => {
                let st = doc.get("State");
                let labels = doc.get("Config").and_then(|c| c.get("Labels"));
                let label = |k: &str| s(labels.and_then(|l| l.get(k)));
                Ok(Some(EgressContainerState {
                    running: st.and_then(|x| x.get("Running")) == Some(&JsValue::Bool(true)),
                    restarting: st.and_then(|x| x.get("Restarting")) == Some(&JsValue::Bool(true)),
                    pid: st
                        .and_then(|x| x.get("Pid"))
                        .and_then(JsValue::as_f64)
                        .unwrap_or(0.0) as u32,
                    digest: label("kin.egress.cfg"),
                    bin: label("kin.egress.bin"),
                    reload: label("kin.egress.reload"),
                }))
            }
            Err(e) => Err(docker_err(e, Missing::Container)),
        }
    }
    async fn run_egress_container(&self, argv: &[String]) -> Result<(), DockerError> {
        // Use the same daemon as inspect/remove, even when DOCKER_HOST points elsewhere.
        let mut cmd = vec![
            "docker".into(),
            format!("--host=unix://{}", self.0.connector().path.display()),
        ];
        cmd.extend_from_slice(argv);
        let result = sh(&[], None, &cmd, Duration::from_secs(30)).await;
        if !result.ok {
            return Err(DockerError::Api {
                status: 502,
                message: "egress container start failed".into(),
            });
        }
        Ok(())
    }
    async fn kill(&self, name: &str, signal: &str) -> Result<(), DockerError> {
        self.0
            .kill(name, signal)
            .await
            .map_err(|e| docker_err(e, Missing::Container))
    }
    async fn container_image(&self, name: &str) -> Result<Option<String>, DockerError> {
        match self.0.inspect_container(name).await {
            Ok(Some(doc)) => Ok(Some(s(doc.get("Image"))).filter(|x| !x.is_empty())),
            Ok(None) => Ok(None),
            Err(e) => Err(docker_err(e, Missing::Container)),
        }
    }
    async fn container_rows(&self) -> Result<Vec<ContainerRow>, DockerError> {
        let rows = self
            .0
            .list_containers()
            .await
            .map_err(|e| docker_err(e, Missing::Container))?;
        Ok(rows
            .iter()
            .map(|r| {
                let label = |k: &str| s(r.get("Labels").and_then(|l| l.get(k)));
                let name = r
                    .get("Names")
                    .and_then(JsValue::as_array)
                    .and_then(|a| a.first())
                    .map(JsValue::to_js_string)
                    .unwrap_or_default();
                ContainerRow {
                    name: name.trim_start_matches('/').to_owned(),
                    label_egress: label("kin.egress"),
                    label_proxy: label("kin.egress.proxy"),
                    label_vm: label("kin.egress.vm"),
                    state: s(r.get("State")),
                }
            })
            .collect())
    }
}

// ------------------------------------------------------------------------------------ host

/// `KIN_EGRESS_CMD_PREFIX` (whitespace-split), for `ss` / `iptables` / `ip` only.
fn command_prefix(prefix: &[String], name: &str) -> Vec<String> {
    if matches!(name, "ss" | "iptables" | "ip") {
        prefix.to_vec()
    } else {
        Vec::new()
    }
}

/// The command to run for a host tool: `<tool_dir>/<name>` when set (tests), else `name`.
fn tool(tool_dir: Option<&Path>, name: &str) -> String {
    match tool_dir {
        Some(d) => d.join(name).to_string_lossy().into_owned(),
        None => name.to_owned(),
    }
}

/// `sh(argv, { timeout })`: stdout / stderr trimmed, non-zero exit = not ok.
async fn sh(
    prefix: &[String],
    tool_dir: Option<&Path>,
    argv: &[String],
    timeout: Duration,
) -> CmdOut {
    let mut cmd: Vec<String> = command_prefix(prefix, &argv[0]);
    cmd.push(tool(tool_dir, &argv[0]));
    cmd.extend(argv[1..].iter().cloned());
    let mut c = tokio::process::Command::new(&cmd[0]);
    c.args(&cmd[1..])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(timeout, c.output()).await {
        Ok(Ok(out)) => CmdOut {
            ok: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).trim().to_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        },
        Ok(Err(e)) => CmdOut::fail(e.to_string()),
        Err(_) => CmdOut::fail(format!("{} timed out", cmd[0])),
    }
}

fn sh_blocking(
    prefix: &[String],
    tool_dir: Option<&Path>,
    argv: &[&str],
    timeout: Duration,
) -> CmdOut {
    let mut cmd: Vec<String> = command_prefix(prefix, argv[0]);
    cmd.push(tool(tool_dir, argv[0]));
    cmd.extend(argv[1..].iter().map(|s| (*s).to_owned()));
    let child = std::process::Command::new(&cmd[0])
        .args(&cmd[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    let Ok(mut child) = child else {
        return CmdOut::fail(format!("{}: spawn failed", cmd[0]));
    };
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return CmdOut::fail(format!("{} timed out", cmd[0]));
            }
        }
    }
    match child.wait_with_output() {
        Ok(out) => CmdOut {
            ok: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).trim().to_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        },
        Err(e) => CmdOut::fail(e.to_string()),
    }
}

/// `iptables` / `ip` on the host (8 s each, optional command prefix). `tool_dir` (tests only)
/// runs `<dir>/iptables` / `<dir>/ip` instead of the `PATH` ones.
#[derive(Clone, Default)]
pub struct SystemHostNet {
    pub prefix: Vec<String>,
    pub tool_dir: Option<PathBuf>,
}

impl HostNet for SystemHostNet {
    async fn iptables(&self, args: &[String]) -> CmdOut {
        let mut argv = vec!["iptables".to_owned()];
        argv.extend(args.iter().cloned());
        sh(
            &self.prefix,
            self.tool_dir.as_deref(),
            &argv,
            Duration::from_secs(8),
        )
        .await
    }
    async fn ip(&self, args: &[String]) -> CmdOut {
        let mut argv = vec!["ip".to_owned()];
        argv.extend(args.iter().cloned());
        sh(
            &self.prefix,
            self.tool_dir.as_deref(),
            &argv,
            Duration::from_secs(8),
        )
        .await
    }
}

/// `listenLinesMatch(stdout, host, port, ownerPid)` (egress.mjs:2331).
pub fn listen_lines_match(stdout: &str, host: &str, port: u32, owner: u32) -> bool {
    let h = if host.is_empty() { "127.0.0.1" } else { host };
    stdout.split('\n').any(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let Some(local) = fields.get(3) else {
            return false;
        };
        let ok = *local == format!("{h}:{port}")
            || *local == format!("0.0.0.0:{port}")
            || *local == format!("*:{port}")
            || *local == format!("[::]:{port}");
        if !ok {
            return false;
        }
        if owner == 0 {
            return true;
        }
        let last = fields.last().copied().unwrap_or("");
        let needle = format!("pid={owner}");
        last.match_indices(&needle).any(|(i, _)| {
            !last[i + needle.len()..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit())
        })
    })
}

/// First `pid=<n>` of `ss -H -ltnp` output (`listenerPid`).
pub fn first_pid(stdout: &str) -> u32 {
    let Some(i) = stdout.find("pid=") else {
        return 0;
    };
    stdout[i + 4..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .unwrap_or(0)
}

/// Host process facts / actions in this PID namespace (vm2d runs with `network_mode: host`; with
/// `KIN_EGRESS_CMD_PREFIX` set Node probes another namespace through `docker run … netshoot`,
/// which vm2d does not do — the prefix is then only applied to `ss` / `iptables` / `ip`).
#[derive(Clone)]
pub struct SystemHostProcs {
    pub prefix: Vec<String>,
    pub proc_root: PathBuf,
    /// Tests only: `<dir>/ss` instead of the `PATH` one.
    pub tool_dir: Option<PathBuf>,
}

impl Default for SystemHostProcs {
    fn default() -> Self {
        Self {
            prefix: Vec::new(),
            proc_root: PathBuf::from(concat!("/", "proc")),
            tool_dir: None,
        }
    }
}

/// `EGRESS_LOG_MAX_BYTES` / `EGRESS_LOG_MAX_BACKUPS`.
const LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;
const LOG_MAX_BACKUPS: u32 = 2;

/// `rotateEgressLogIfOversized(logPath)`.
pub fn rotate_log_if_oversized(log: &Path) -> bool {
    match std::fs::symlink_metadata(log) {
        Ok(m) if !m.file_type().is_symlink() && m.len() >= LOG_MAX_BYTES => {}
        _ => return false,
    }
    let name = |i: u32| PathBuf::from(format!("{}.{i}", log.to_string_lossy()));
    let _ = std::fs::remove_file(name(LOG_MAX_BACKUPS));
    for i in (1..LOG_MAX_BACKUPS).rev() {
        let src = name(i);
        if std::fs::symlink_metadata(&src).is_ok_and(|m| !m.file_type().is_symlink()) {
            let _ = std::fs::rename(&src, name(i + 1));
        }
    }
    std::fs::rename(log, name(1)).is_ok()
}

impl HostProcs for SystemHostProcs {
    fn alive(&self, pid: u32) -> bool {
        if pid == 0 || pid > i32::MAX as u32 {
            return false;
        }
        // SAFETY: signal 0 only checks the pid.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    fn cmdline(&self, pid: u32) -> String {
        std::fs::read(self.proc_root.join(pid.to_string()).join("cmdline"))
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default()
    }
    fn exe(&self, pid: u32) -> String {
        std::fs::read_link(self.proc_root.join(pid.to_string()).join("exe"))
            .map(|p| p.to_string_lossy().trim().to_owned())
            .unwrap_or_default()
    }
    fn egress_pids(&self) -> Vec<u32> {
        let Ok(rd) = std::fs::read_dir(&self.proc_root) else {
            return Vec::new();
        };
        let mut out: Vec<u32> = rd
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
            .filter(|p| *p > 0)
            .filter(|p| {
                let c = self.cmdline(*p);
                c.contains("kin-egress") || c.contains("kin-proxy")
            })
            .collect();
        out.sort_unstable();
        out
    }
    fn listener_pid(&self, port: u32) -> u32 {
        let r = sh_blocking(
            &self.prefix,
            self.tool_dir.as_deref(),
            &["ss", "-H", "-ltnp", &format!("sport = :{port}")],
            Duration::from_secs(2),
        );
        first_pid(&r.stdout)
    }
    fn listening(&self, host: &str, port: u32, owner_pid: u32) -> Option<bool> {
        let filter = format!("sport = :{port}");
        let args: Vec<&str> = if owner_pid != 0 {
            vec!["ss", "-H", "-ltnp", &filter]
        } else {
            vec!["ss", "-H", "-ltn", &filter]
        };
        let r = sh_blocking(
            &self.prefix,
            self.tool_dir.as_deref(),
            &args,
            Duration::from_secs(2),
        );
        if !r.ok {
            return None;
        }
        Some(listen_lines_match(&r.stdout, host, port, owner_pid))
    }
    fn spawn_helper(&self, bin: &str, cfg_path: &str) -> Result<u32, String> {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::process::CommandExt;
        let log = Path::new(cfg_path)
            .parent()
            .unwrap_or(Path::new("."))
            .join("egress.log");
        rotate_log_if_oversized(&log);
        let fd = (!std::fs::symlink_metadata(&log).is_ok_and(|m| m.file_type().is_symlink()))
            .then(|| {
                std::fs::OpenOptions::new()
                    .append(true)
                    .create(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&log)
                    .ok()
            })
            .flatten();
        let mut cmd = std::process::Command::new(bin);
        cmd.arg("-config")
            .arg(cfg_path)
            .env("KIN_EGRESS_LOG_FILE", &log)
            .stdin(std::process::Stdio::null());
        match &fd {
            Some(f) => {
                let a = f.try_clone().map_err(|e| e.to_string())?;
                cmd.stdout(a)
                    .stderr(f.try_clone().map_err(|e| e.to_string())?);
            }
            None => {
                cmd.stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
            }
        }
        // `detached: true`: its own session, never reaped with vm2d.
        cmd.process_group(0);
        let child = cmd.spawn().map_err(|e| {
            format!(
                "egress_spawn_failed: {}",
                crate::seed::errno_code(&e).unwrap_or_else(|| e.to_string())
            )
        })?;
        let pid = child.id();
        // Reap it in the background if it exits while vm2d runs (no zombie).
        std::thread::spawn(move || {
            let mut c = child;
            let _ = c.wait();
        });
        Ok(pid)
    }
    fn signal(&self, pid: u32, signal: &str) -> bool {
        let sig = match signal {
            "TERM" => libc::SIGTERM,
            "KILL" => libc::SIGKILL,
            "HUP" => libc::SIGHUP,
            _ => return false,
        };
        if pid == 0 || pid > i32::MAX as u32 {
            return false;
        }
        // SAFETY: plain signal delivery to a pid we own.
        unsafe { libc::kill(pid as libc::pid_t, sig) == 0 }
    }
}

// ------------------------------------------------------------------------------------ executor

/// What the executor runs with (vm2d builds one).
pub struct EgressExec<D: EgressDocker + 'static, H: HostNet + 'static, P: HostProcs + 'static> {
    pub docker: D,
    pub host: H,
    pub procs: P,
    pub project_root: String,
    pub container: Option<HelperContainer>,
    /// `resolveEgressBin({ projectRoot })`: (bin, Go kin-egress?).
    pub bin: PathBuf,
    pub engine_go: bool,
    /// `KIN_PROXY_INTERNAL_PROBE=1`.
    pub internal_probe_env: bool,
    /// One sequence per exit (`runExclusiveProxyEgress`).
    pub ops: NetOps,
    /// Listener / exit poll interval (Node 50 ms; tests 0).
    pub poll: Duration,
}

/// The production executor.
pub type HostEgressExec = EgressExec<EngineEgressDocker, SystemHostNet, SystemHostProcs>;

pub struct HelperContainer {
    pub name: String,
    pub platform: String,
    pub host_root: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum HelperStatus {
    Process(u32),
    Container,
    Pending,
    Down,
}

impl<D: EgressDocker, H: HostNet, P: HostProcs> EgressExec<D, H, P> {
    fn egress<'a>(&'a self, cfg: Option<&'a JsObject>, bin: &'a str) -> Egress<'a, D, H, P> {
        Egress {
            docker: &self.docker,
            host: &self.host,
            procs: &self.procs,
            project_root: &self.project_root,
            pool_config: cfg,
            runtime: if self.container.is_some() {
                Runtime::Container
            } else {
                Runtime::Process
            },
            bin,
            engine_go: self.engine_go,
            internal_probe_env: self.internal_probe_env,
            host_root: self.container.as_ref().map_or("", |c| &c.host_root),
            platform: self.container.as_ref().map_or("", |c| &c.platform),
            self_container: self.container.as_ref().map_or("", |c| &c.name),
            poll: self.poll,
        }
    }

    /// `ensureProxyEgress(projectRoot, proxy)` for one exit row (`pool_config` =
    /// `settings.proxy_pool_config`). The row is the caller's; nothing here picks one.
    pub async fn ensure_proxy(
        &self,
        proxy: &JsValue,
        pool_config: Option<&JsObject>,
    ) -> Result<Value, String> {
        let bin = self.bin.to_string_lossy().into_owned();
        let e = self.egress(pool_config, &bin);
        if vm2_slot::naming::is_local_egress_proxy(Some(proxy)) {
            // `ensureLocalProxyEgress(proxy)` (egress.mjs:2366), not under the exit's lane.
            let id = proxy
                .get("id")
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string)
                .unwrap_or_else(|| vm2_slot::naming::LOCAL_EGRESS_ID.into());
            let net = e.ensure_local_proxy_egress(proxy).await?;
            return Ok(
                json!({ "ok": true, "mode": "local", "name": net.name, "network": net.name,
                "subnet": net.subnet, "gateway": net.gateway, "bridge": net.bridge,
                "reused": net.reused, "proxy_id": id }),
            );
        }
        let st = e
            .ensure_proxy_egress(&self.ops, proxy)
            .await?
            .ok_or_else(|| "egress network missing; refusing host fallback".to_owned())?;
        // `startProxyEgress`'s answer (egress.mjs:2479).
        Ok(json!({
            "ok": true, "network": st.network, "bridge": st.bridge, "subnet": st.subnet,
            "gateway": st.gateway, "ports": { "tcp": st.ports.tcp, "dns": st.ports.dns },
            "pid": st.pid, "proxy_id": proxy.get("id").map(JsValue::to_js_string),
        }))
    }

    /// `stopProxyEgress(projectRoot, proxyId)` (rules, helper, network of that exit only).
    pub async fn stop_proxy(&self, proxy_id: &str, pool_config: Option<&JsObject>) {
        let bin = self.bin.to_string_lossy().into_owned();
        let e = self.egress(pool_config, &bin);
        let key = vm2_slot::naming::egress_run_dir(&self.project_root, proxy_id);
        let _ = self
            .ops
            .exclusive(&key, async { e.stop_proxy_egress(proxy_id, None).await })
            .await;
    }

    /// `slotEgressFollowsProxy(vmId, proxyId)`'s Docker half (panel-routes.mjs:1166, I2c): is the
    /// slot's running container on this host's daemon attached to the exit's network? Node asks the
    /// local daemon (`docker inspect kin-<id>`) for every slot, so a node slot reads as missing.
    /// `{ ok: true, checked: true, running: false }` (missing / stopped), `{ ok: true, checked: true,
    /// network }`, `{ ok: false, checked: true, network, want }`, or `{ ok: null, checked: false,
    /// error }` when Docker could not answer (only an Engine 404 naming the container is "missing").
    /// Reads only; the caller puts the hold.
    pub async fn container_follows(&self, vm_id: &str, proxy_id: &str) -> Value {
        let name = vm2_slot::naming::container_name(vm_id);
        match self.docker.inspect(&name).await {
            Err(DockerError::NotFound) => json!({ "ok": true, "checked": true, "running": false }),
            Err(e) => {
                let text = match e {
                    DockerError::Api { message, .. } => message,
                    DockerError::Unreachable(m) => m,
                    DockerError::NotFound => String::new(),
                };
                let text = text.trim().to_owned();
                json!({ "ok": Value::Null, "checked": false,
                    "error": if text.is_empty() { "docker inspect failed".to_owned() } else { text } })
            }
            Ok(c) => {
                let info = &c.inspected.info;
                if !info.running {
                    return json!({ "ok": true, "checked": true, "running": false });
                }
                let want = vm2_slot::naming::network_name(proxy_id);
                let have = info.network_mode.clone().unwrap_or_default();
                if have == want {
                    json!({ "ok": true, "checked": true, "network": want })
                } else {
                    json!({ "ok": false, "checked": true, "network": have, "want": want })
                }
            }
        }
    }

    /// `LOCAL_HOST.setProxyEgressEnabled(vm, projectRoot, enabled)` (slot-host.mjs:283, I2c) for
    /// the exit row `proxy`: on → `ensureProxyEgress(projectRoot, proxy)`; off → stop only that
    /// exit's helper (`stopEgressProcess`, wait ≤ 2 s for it to go, `stopEgressProcess` again).
    /// Networks, iptables, containers and bindings stay. `{ ok, error? }`.
    pub async fn set_proxy_egress_enabled(
        &self,
        proxy: &JsValue,
        enabled: bool,
        pool_config: Option<&JsObject>,
    ) -> Value {
        if enabled {
            return match self.ensure_proxy(proxy, pool_config).await {
                Ok(v) => v,
                Err(error) => json!({ "ok": false, "error": error }),
            };
        }
        let id = proxy
            .get("id")
            .map(JsValue::to_js_string)
            .unwrap_or_default();
        let bin = self.bin.to_string_lossy().into_owned();
        let e = self.egress(pool_config, &bin);
        if let Err(error) = e.stop_egress_process(&id).await {
            return json!({ "ok": false, "error": error });
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while e.helper_status(&id).is_some() {
            if std::time::Instant::now() >= deadline {
                return json!({ "ok": false, "error": "egress_stop_timeout" });
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        match e.stop_egress_process(&id).await {
            Ok(pending) => json!({ "ok": true, "pending": pending }),
            Err(error) => json!({ "ok": false, "error": error }),
        }
    }

    /// The proxy probe's `repairEgress(proxy, shouldStart)` (server.mjs:927 →
    /// `ensureProxyEgress(projectRoot, proxy, { shouldStart })`, egress.mjs:2414): rebuild the
    /// helper of THIS exit row only; inside the exit's lane `shouldStart()` is asked first and a
    /// `false` answers `probe_superseded` without touching anything. Never picks another row,
    /// never writes a slot record.
    pub async fn repair_proxy(
        &self,
        proxy: &JsValue,
        should_start: &(dyn Fn() -> bool + Send + Sync),
        pool_config: Option<&JsObject>,
    ) -> Result<Value, String> {
        if vm2_slot::naming::is_local_egress_proxy(Some(proxy)) {
            return self.ensure_proxy(proxy, pool_config).await;
        }
        let key = vm2_slot::naming::egress_run_dir(
            &self.project_root,
            &proxy
                .get("id")
                .map(JsValue::to_js_string)
                .unwrap_or_default(),
        );
        let bin = self.bin.to_string_lossy().into_owned();
        let e = self.egress(pool_config, &bin);
        let started = self
            .ops
            .exclusive(&key, async {
                if !should_start() {
                    return Err("probe_superseded".to_owned());
                }
                e.start_proxy_egress(proxy, None).await
            })
            .await?;
        Ok(json!({
            "ok": true, "network": started.network, "bridge": started.bridge, "subnet": started.subnet,
            "gateway": started.gateway, "ports": { "tcp": started.ports.tcp, "dns": started.ports.dns },
            "pid": started.pid, "proxy_id": proxy.get("id").map(JsValue::to_js_string),
        }))
    }

    pub async fn helper_status(&self, proxy_id: &str) -> HelperStatus {
        if self.container.is_some() {
            let name = vm2_slot::naming::egress_container_name(proxy_id);
            return match self.docker.egress_container(&name).await {
                Ok(Some(st)) if st.restarting => HelperStatus::Pending,
                Ok(Some(st)) if st.running => HelperStatus::Container,
                Ok(_) => HelperStatus::Down,
                Err(_) => HelperStatus::Pending,
            };
        }
        let bin = self.bin.to_string_lossy().into_owned();
        self.egress(None, &bin)
            .helper_status(proxy_id)
            .map_or(HelperStatus::Down, |(pid, _)| HelperStatus::Process(pid))
    }

    /// One query through the exit's running helper ([`replace::dns_forwards`]).
    pub async fn forwards(&self, proxy_id: &str) -> Result<(), String> {
        let path = Path::new(&vm2_slot::naming::egress_run_dir(
            &self.project_root,
            proxy_id,
        ))
        .join("egress.json");
        let listen = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v["listen_dns"].as_str().map(str::to_owned))
            .ok_or_else(|| format!("no listen_dns in {}", path.display()))?;
        // A name no cache holds, so the answer has to come through the upstream.
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let name = format!("kin-{nonce:x}.example.com");
        replace::dns_forwards(&listen, &name, replace::FORWARD_TIMEOUT).await
    }

    /// The program a new helper would start from (see [`replace`]).
    pub fn wanted_program(&self) -> Result<replace::Program, String> {
        std::fs::read(&self.bin)
            .map(|b| replace::Program::of(&b))
            .map_err(|e| format!("cannot read {}: {e}", self.bin.display()))
    }

    /// The program the exit's helper is running, `None` = none is running. Read from the running
    /// process, not the file on disk or the container label: Docker restarts a helper onto
    /// whatever file is there by then, while the label keeps naming the old one.
    pub async fn running_program(
        &self,
        proxy_id: &str,
    ) -> Result<Option<replace::Program>, String> {
        match self.helper_status(proxy_id).await {
            HelperStatus::Down => Ok(None),
            HelperStatus::Pending => Err("helper state unavailable".to_owned()),
            HelperStatus::Process(pid) => std::fs::read(format!("/proc/{pid}/exe"))
                .map(|b| Some(replace::Program::of(&b)))
                .map_err(|e| format!("cannot read the program of pid {pid}: {e}")),
            HelperStatus::Container => {
                let name = vm2_slot::naming::egress_container_name(proxy_id);
                // Hashed inside the container: exec output is capped far below a program's size.
                let req = ExecRequest {
                    cmd: ["sh", "-c", replace::PROBE, "sh", replace::GO_MARKER]
                        .map(str::to_owned)
                        .to_vec(),
                    ..ExecRequest::default()
                };
                let out = DockerApi::exec(&self.docker, &name, &req)
                    .await
                    .map_err(|e| format!("docker exec {name}: {e}"))?;
                replace::Program::from_probe(&String::from_utf8_lossy(&out.stdout))
                    .filter(|_| out.exit_code == 0)
                    .map(Some)
                    .ok_or_else(|| {
                        format!(
                            "docker exec {name}: cannot read the program ({})",
                            out.exit_code
                        )
                    })
            }
        }
    }

    /// Restart the exit's helper container, so that it runs the program now on disk.
    pub async fn restart_helper(&self, proxy_id: &str) -> Result<(), String> {
        let name = vm2_slot::naming::egress_container_name(proxy_id);
        DockerApi::stop(&self.docker, &name, 5)
            .await
            .map_err(|e| format!("docker stop {name}: {e}"))?;
        DockerApi::start(&self.docker, &name)
            .await
            .map_err(|e| format!("docker start {name}: {e}"))
    }

    /// `persistedEgressRoutes(projectRoot, sharedEgressId(nodeId)).length` (egress.mjs:2694): the
    /// routes the node's shared helper is configured with (0 = no shared helper).
    pub fn shared_routes(&self, node_id: &str) -> usize {
        let id = vm2_slot::naming::shared_egress_id(node_id);
        let path = Path::new(&vm2_slot::naming::egress_run_dir(&self.project_root, &id))
            .join("egress.json");
        std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.get("routes").and_then(Value::as_array).map(Vec::len))
            .unwrap_or(0)
    }

    /// The start path's exit (`vm-runtime.mjs:2026-2031`): build the plumbing of the exit the
    /// record names — and only that one — then `{ ok, network }`, or Node's refusal.
    pub async fn ensure_for_vm(&self, vm: &Value, pool_config: Option<&JsObject>) -> Value {
        let js = from_serde(vm);
        let proxy = js.get("proxy").cloned().unwrap_or(JsValue::Null);
        let v6 = pool_config.and_then(|c| c.get("ipv6_enabled")) == Some(&JsValue::Bool(true));
        if let Some(reason) = vm2_slot::socks::proxy_blocked_reason(Some(&proxy), v6) {
            return json!({ "ok": false, "status": 409, "code": "proxy_unavailable", "error": reason });
        }
        if vm2_slot::naming::is_shared_mode_vm(&js) {
            // Shared egress (one helper per node) is not built here (H-13): keep or refuse.
            let network = vm2_slot::naming::slot_network_for_vm(&js);
            return match self.docker.network_inspect(&network).await {
                Ok(Some(_)) => json!({ "ok": true, "network": network }),
                Ok(None) => json!({ "ok": false, "code": "egress_network_missing",
                    "error": "egress network missing; refusing host fallback", "network": network }),
                Err(e) => {
                    json!({ "ok": false, "code": "docker_unavailable", "error": e.to_string() })
                }
            };
        }
        match self.ensure_proxy(&proxy, pool_config).await {
            Ok(v) => {
                let network = v
                    .get("network")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                // :2031 an exit without a network never falls back to host / bridge.
                if network.is_empty() {
                    return json!({ "ok": false, "code": "egress_network_missing",
                        "error": "egress network missing; refusing host fallback" });
                }
                // The network built is the record's exit network, never another one.
                let want = vm2_slot::naming::slot_network_for_vm(&js);
                if network != want {
                    return json!({ "ok": false, "code": "egress_network_mismatch",
                        "error": format!("egress network {network} is not the slot's {want}") });
                }
                v
            }
            Err(error) => json!({ "ok": false, "code": "egress_unavailable", "error": error }),
        }
    }
}

/// `slotsStillOnEgress(proxyId)` from a network document: slot ids (`kin-<id>`, not helpers).
pub fn slots_on_network(view: &NetworkView) -> Vec<String> {
    view.containers
        .iter()
        .map(|(n, _)| n.trim().to_owned())
        .filter(|n| {
            n.starts_with("kin-") && !n.starts_with("kin-egress") && !n.starts_with("kin-eg-")
        })
        .map(|n| n[4..].to_owned())
        .collect()
}

/// The IPv6 policy as `configuredIpv6Enabled()` reads it now (Node re-reads the settings row at
/// every step): `(ipv6_enabled, proxy_pool_config)`.
pub type Ipv6Policy<'p> = &'p (dyn Fn() -> BoxFut<'p, (bool, Option<JsObject>)> + Send + Sync);

/// `syncIpv6ProxyEgress(projectRoot, proxyPool)` (proxy-policy-runtime.mjs:7, no `nodeId`; I2c):
/// with IPv6 off, stop the helper of every IPv6 pool row; then for every slot on an IPv6 exit,
/// stop (off) or resume (on, running slots only) that exit's helper, re-applying the policy if it
/// changed meanwhile. Bridges, containers and bindings stay. `rows` = the pool's rows in order,
/// `vms` = the slot records (`listVms` → `getVm`). Node slots (`node_id`) are refused
/// (`remote_egress_unsupported`, DIFFERENCES H-18): no cluster node runs in production.
pub async fn sync_ipv6_proxy_egress(
    exec: &dyn VmEgress,
    rows: &[JsObject],
    vms: &[JsObject],
    policy: Ipv6Policy<'_>,
) -> Vec<Value> {
    let fam6 = |p: &JsValue| vm2_slot::socks::socks_proxy_family(Some(p)) == 6;
    // `result.error || null`, `ok: result.ok`.
    let err_of = |r: &Value| match r.get("error") {
        Some(Value::Null) | Some(Value::Bool(false)) | None => Value::Null,
        Some(Value::String(s)) if s.is_empty() => Value::Null,
        Some(v) => v.clone(),
    };
    let ok_of = |r: &Value| r.get("ok").cloned().unwrap_or(Value::Null);
    let id_of =
        |v: &JsValue| vm2_slot::json_bridge::to_serde(v.get("id").unwrap_or(&JsValue::Null));
    let mut results = Vec::new();
    if !policy().await.0 {
        for proxy in rows {
            let (on, cfg) = policy().await;
            if on {
                break;
            }
            let p = JsValue::Object(proxy.clone());
            if !fam6(&p) {
                continue;
            }
            // `slotHost({ proxy })` is this host.
            let r = exec.set_proxy_egress_enabled(&p, false, cfg.as_ref()).await;
            results.push(json!({ "proxy_id": id_of(&p), "ok": ok_of(&r), "error": err_of(&r) }));
        }
    }
    for vm in vms {
        let proxy = vm.get("proxy").cloned().unwrap_or(JsValue::Null);
        if !fam6(&proxy) {
            continue;
        }
        let running = vm.get("status").and_then(JsValue::as_str) == Some("running");
        let (enabled, cfg) = policy().await;
        if enabled && !running {
            continue;
        }
        let (pid, vid) = (id_of(&proxy), id_of(&JsValue::Object(vm.clone())));
        if vm.get("node_id").is_some_and(JsValue::truthy) {
            results.push(json!({ "proxy_id": pid, "vm_id": vid, "ok": false,
                "error": "remote_egress_unsupported" }));
            continue;
        }
        let mut r = exec
            .set_proxy_egress_enabled(&proxy, enabled, cfg.as_ref())
            .await;
        // Another settings write may have landed meanwhile: apply the current policy.
        let (current, cfg) = policy().await;
        if current != enabled && (!current || running) {
            r = exec
                .set_proxy_egress_enabled(&proxy, current, cfg.as_ref())
                .await;
        }
        results
            .push(json!({ "proxy_id": pid, "vm_id": vid, "ok": ok_of(&r), "error": err_of(&r) }));
    }
    results
}

/// Boxed form for vm2d (dyn-friendly).
pub trait VmEgress: Send + Sync {
    fn ensure_for_vm<'a>(
        &'a self,
        vm: &'a Value,
        pool_config: Option<&'a JsObject>,
    ) -> BoxFut<'a, Value>;
    fn ensure_proxy<'a>(
        &'a self,
        proxy: &'a JsValue,
        pool_config: Option<&'a JsObject>,
    ) -> BoxFut<'a, Result<Value, String>>;
    fn stop_proxy<'a>(
        &'a self,
        proxy_id: &'a str,
        pool_config: Option<&'a JsObject>,
    ) -> BoxFut<'a, ()>;
    fn network<'a>(&'a self, name: &'a str) -> BoxFut<'a, Result<Option<NetworkView>, String>>;
    /// [`EgressExec::container_follows`].
    fn container_follows<'a>(&'a self, vm_id: &'a str, proxy_id: &'a str) -> BoxFut<'a, Value>;
    /// [`EgressExec::set_proxy_egress_enabled`].
    fn set_proxy_egress_enabled<'a>(
        &'a self,
        proxy: &'a JsValue,
        enabled: bool,
        pool_config: Option<&'a JsObject>,
    ) -> BoxFut<'a, Value>;
    /// [`EgressExec::shared_routes`].
    fn shared_routes(&self, node_id: &str) -> usize;
    /// [`EgressExec::wanted_program`].
    fn wanted_program(&self) -> Result<replace::Program, String>;
    /// [`EgressExec::running_program`].
    fn running_program<'a>(
        &'a self,
        proxy_id: &'a str,
    ) -> BoxFut<'a, Result<Option<replace::Program>, String>>;
    /// [`EgressExec::restart_helper`].
    fn restart_helper<'a>(&'a self, proxy_id: &'a str) -> BoxFut<'a, Result<(), String>>;
    /// [`EgressExec::forwards`].
    fn forwards<'a>(&'a self, proxy_id: &'a str) -> BoxFut<'a, Result<(), String>>;
    fn helper_status<'a>(&'a self, proxy_id: &'a str) -> BoxFut<'a, HelperStatus>;
    /// Bridge recovery must not replace a helper on an inconclusive Docker inspect.
    fn helper_alive<'a>(&'a self, proxy_id: &'a str) -> BoxFut<'a, bool> {
        Box::pin(async move { self.helper_status(proxy_id).await != HelperStatus::Down })
    }
    /// [`EgressExec::repair_proxy`].
    fn repair_proxy<'a>(
        &'a self,
        proxy: &'a JsValue,
        should_start: &'a (dyn Fn() -> bool + Send + Sync),
        pool_config: Option<&'a JsObject>,
    ) -> BoxFut<'a, Result<Value, String>>;
    /// Scan deleted-proxy egress residue (`A2_full`, `egress-residue.mjs scanResidue`).
    fn scan_egress_residue<'a>(
        &'a self,
        live: &'a vm2_slot::egress::residue::LiveSet,
    ) -> BoxFut<'a, vm2_slot::egress::residue::Scan> {
        let _ = live;
        Box::pin(async { vm2_slot::egress::residue::Scan::default() })
    }
    /// Clean a confirmed deleted-proxy egress residue item (`A2_full`) against a fresh scan.
    fn clean_egress_residue_item<'a>(
        &'a self,
        live: &'a vm2_slot::egress::residue::LiveSet,
        kind: &'a str,
        name: &'a str,
    ) -> BoxFut<'a, Result<bool, String>> {
        let _ = (live, kind, name);
        Box::pin(async { Err("egress_residue_cleanup_unwired".to_owned()) })
    }
}

impl<D: EgressDocker, H: HostNet, P: HostProcs> VmEgress for EgressExec<D, H, P> {
    fn ensure_for_vm<'a>(
        &'a self,
        vm: &'a Value,
        pool_config: Option<&'a JsObject>,
    ) -> BoxFut<'a, Value> {
        Box::pin(EgressExec::ensure_for_vm(self, vm, pool_config))
    }
    fn ensure_proxy<'a>(
        &'a self,
        proxy: &'a JsValue,
        pool_config: Option<&'a JsObject>,
    ) -> BoxFut<'a, Result<Value, String>> {
        Box::pin(EgressExec::ensure_proxy(self, proxy, pool_config))
    }
    fn stop_proxy<'a>(
        &'a self,
        proxy_id: &'a str,
        pool_config: Option<&'a JsObject>,
    ) -> BoxFut<'a, ()> {
        Box::pin(EgressExec::stop_proxy(self, proxy_id, pool_config))
    }
    fn network<'a>(&'a self, name: &'a str) -> BoxFut<'a, Result<Option<NetworkView>, String>> {
        Box::pin(async move {
            self.docker
                .network_inspect(name)
                .await
                .map_err(|e| e.to_string())
        })
    }
    fn container_follows<'a>(&'a self, vm_id: &'a str, proxy_id: &'a str) -> BoxFut<'a, Value> {
        Box::pin(EgressExec::container_follows(self, vm_id, proxy_id))
    }
    fn set_proxy_egress_enabled<'a>(
        &'a self,
        proxy: &'a JsValue,
        enabled: bool,
        pool_config: Option<&'a JsObject>,
    ) -> BoxFut<'a, Value> {
        Box::pin(EgressExec::set_proxy_egress_enabled(
            self,
            proxy,
            enabled,
            pool_config,
        ))
    }
    fn shared_routes(&self, node_id: &str) -> usize {
        EgressExec::shared_routes(self, node_id)
    }
    fn wanted_program(&self) -> Result<replace::Program, String> {
        EgressExec::wanted_program(self)
    }
    fn running_program<'a>(
        &'a self,
        proxy_id: &'a str,
    ) -> BoxFut<'a, Result<Option<replace::Program>, String>> {
        Box::pin(EgressExec::running_program(self, proxy_id))
    }
    fn restart_helper<'a>(&'a self, proxy_id: &'a str) -> BoxFut<'a, Result<(), String>> {
        Box::pin(EgressExec::restart_helper(self, proxy_id))
    }
    fn forwards<'a>(&'a self, proxy_id: &'a str) -> BoxFut<'a, Result<(), String>> {
        Box::pin(EgressExec::forwards(self, proxy_id))
    }
    fn helper_status<'a>(&'a self, proxy_id: &'a str) -> BoxFut<'a, HelperStatus> {
        Box::pin(EgressExec::helper_status(self, proxy_id))
    }
    fn repair_proxy<'a>(
        &'a self,
        proxy: &'a JsValue,
        should_start: &'a (dyn Fn() -> bool + Send + Sync),
        pool_config: Option<&'a JsObject>,
    ) -> BoxFut<'a, Result<Value, String>> {
        Box::pin(EgressExec::repair_proxy(
            self,
            proxy,
            should_start,
            pool_config,
        ))
    }
    fn scan_egress_residue<'a>(
        &'a self,
        live: &'a vm2_slot::egress::residue::LiveSet,
    ) -> BoxFut<'a, vm2_slot::egress::residue::Scan> {
        Box::pin(async move {
            vm2_slot::egress::residue::scan_residue(
                &self.project_root,
                &self.docker,
                &self.host,
                live,
            )
            .await
        })
    }
    fn clean_egress_residue_item<'a>(
        &'a self,
        live: &'a vm2_slot::egress::residue::LiveSet,
        kind: &'a str,
        name: &'a str,
    ) -> BoxFut<'a, Result<bool, String>> {
        Box::pin(async move {
            if let Some(refusal) = vm2_slot::egress::residue::sweep_refusal(live, false) {
                return Err(refusal);
            }
            let scan = vm2_slot::egress::residue::scan_residue(
                &self.project_root,
                &self.docker,
                &self.host,
                live,
            )
            .await;
            // P1-B: Abort repair fail-closed whenever ANY dependent inventory source (especially
            // Docker networks/containers) was unavailable so we NEVER delete live bridges/chains!
            if !scan.unavailable.is_empty() {
                return Err(format!(
                    "egress_residue_scan_incomplete: unavailable={}",
                    scan.unavailable.join(",")
                ));
            }
            let plan = vm2_slot::egress::residue::cleanup_plan(&scan, true);
            let Some(entry) = plan.into_iter().find(|e| e.kind == kind && e.name == name) else {
                // Re-scan found it is no longer an orphan.
                return Ok(false);
            };
            let mut errors = Vec::new();
            for step in &entry.steps {
                match entry.kind {
                    "container" => {
                        let cname = step.last().map(String::as_str).unwrap_or(name);
                        if self.docker.remove(cname, true).await.is_err() {
                            errors.push("docker_container_remove_failed");
                        }
                    }
                    "network" => {
                        let nname = step.last().map(String::as_str).unwrap_or(name);
                        if let Err(e) = self.docker.network_remove(nname).await {
                            errors.push(match e {
                                DockerError::Api { status: 403, .. } => "docker_network_forbidden",
                                DockerError::Api { status: 409, .. } => "docker_network_in_use",
                                _ => "docker_network_remove_failed",
                            });
                        }
                    }
                    "iptables" => {
                        let res = self.host.iptables(step).await;
                        if !res.ok {
                            errors.push("iptables_cleanup_failed");
                        }
                    }
                    "bridge" => {
                        let res = self.host.ip(step).await;
                        if !res.ok {
                            errors.push("bridge_cleanup_failed");
                        }
                    }
                    "rundir" => {
                        if let Some(dir) = step.first() {
                            let p = std::path::Path::new(dir);
                            // P1-A: Align with scanner's canonical root (`data/run/egress`,
                            // `vm2-slot/src/egress/residue.rs:170`)!
                            let allowed_root = std::path::Path::new(&self.project_root)
                                .join("data")
                                .join("run")
                                .join("egress");
                            let safe_child = p.parent() == Some(allowed_root.as_path())
                                && p.file_name().is_some_and(|n| n != "." && n != "..");
                            if safe_child {
                                if let Err(e) = std::fs::remove_dir_all(p)
                                    && e.kind() != std::io::ErrorKind::NotFound
                                {
                                    errors.push("egress_rundir_remove_failed");
                                }
                            } else {
                                errors.push("egress_rundir_outside_root");
                            }
                        }
                    }
                    _ => {}
                }
            }
            if !errors.is_empty() {
                return Err(errors.join("; "));
            }
            Ok(true)
        })
    }
}

#[cfg(test)]
mod p1_2_egress_scan_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;
    use vm2_slot::egress::HostNet;
    use vm2_slot::egress::residue::{LiveSet, cleanup_plan};

    #[tokio::test]
    async fn residue_network_removal_rejects_forbidden_and_in_use() {
        let socket =
            std::env::temp_dir().join(format!("egress-remove-{}.sock", std::process::id()));
        let listener = UnixListener::bind(&socket).unwrap();
        let docker = EngineEgressDocker(Arc::new(Engine::unix(&socket, "")));
        for code in [204, 404, 403, 409] {
            let respond = async {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0; 1024];
                let n = stream.read(&mut buf).await.unwrap();
                assert!(buf[..n].starts_with(b"DELETE /networks/"));
                let reply = format!(
                    "HTTP/1.1 {code} Response\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
            };
            let (result, ()) = tokio::join!(docker.network_remove("orphan"), respond);
            if matches!(code, 403 | 409) {
                assert!(matches!(result, Err(DockerError::Api { status, .. }) if status == code));
            } else {
                result.unwrap();
            }
        }
        std::fs::remove_file(socket).unwrap();
    }

    struct FakeHostNet;
    impl HostNet for FakeHostNet {
        async fn iptables(&self, args: &[String]) -> vm2_slot::egress::CmdOut {
            if args.iter().any(|a| a == "-S") {
                return vm2_slot::egress::CmdOut {
                    ok: true,
                    stdout: "-N KEGlive123\n-A KEGlive123 -o keglive123 -j ACCEPT\n".into(),
                    stderr: String::new(),
                };
            }
            vm2_slot::egress::CmdOut {
                ok: true,
                stdout: String::new(),
                stderr: String::new(),
            }
        }
        async fn ip(&self, args: &[String]) -> vm2_slot::egress::CmdOut {
            if args.iter().any(|a| a == "link") && args.iter().any(|a| a == "show") {
                return vm2_slot::egress::CmdOut {
                    ok: true,
                    stdout: "7: keglive123: <BROADCAST,UP> mtu 1500\n".into(),
                    stderr: String::new(),
                };
            }
            vm2_slot::egress::CmdOut {
                ok: true,
                stdout: String::new(),
                stderr: String::new(),
            }
        }
    }

    async fn spawn_fake_docker_socket(
        sock_path: &std::path::Path,
        list_body: String,
        inspect_body: String,
    ) -> tokio::task::JoinHandle<()> {
        let _ = std::fs::remove_file(sock_path);
        let listener = UnixListener::bind(sock_path).unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let lb = list_body.clone();
                let ib = inspect_body.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let body =
                        if first.contains("/networks?") || first.starts_with("GET /networks ") {
                            lb
                        } else if first.contains("/networks/") {
                            ib
                        } else if first.contains("/containers/json") {
                            "[]".to_owned()
                        } else {
                            "{}".to_owned()
                        };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        })
    }

    #[tokio::test]
    async fn p1_2_egress_exec_both_scans_reject_same_name_different_id_and_kin_slot_net_empty_bridge()
     {
        let tmp = std::env::temp_dir().join(format!(
            "kin-p1-2-egress-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let live = LiveSet {
            proxy_ids: vec!["px-live".into()],
            vm_ids: vec!["vm-live".into()],
            complete: true,
            reason: String::new(),
        };

        // Case A: Same network Name (`kin-eg-px-live`) in list vs inspect, DIFFERENT immutable Id!
        let sock_a = tmp.join("docker-a.sock");
        let h_a = spawn_fake_docker_socket(
            &sock_a,
            r#"[{"Id":"net-id-listed-111","Name":"kin-eg-px-live","Driver":"bridge"}]"#.into(),
            r#"{"Id":"net-id-inspected-999","Name":"kin-eg-px-live","Driver":"bridge","Options":{"com.docker.network.bridge.name":"keglive123"}}"#.into(),
        )
        .await;
        let exec_a = EgressExec {
            container: None,
            docker: EngineEgressDocker(Arc::new(Engine::unix(&sock_a, ""))),
            host: FakeHostNet,
            procs: SystemHostProcs {
                prefix: Vec::new(),
                proc_root: PathBuf::from("/proc"),
                tool_dir: None,
            },
            project_root: tmp.to_string_lossy().to_string(),
            bin: PathBuf::new(),
            engine_go: false,
            internal_probe_env: false,
            ops: NetOps::default(),
            poll: Duration::from_millis(0),
        };
        let scan_a = exec_a.scan_egress_residue(&live).await;
        assert!(
            scan_a.unavailable.contains(&"network"),
            "initial scan must reject same-name/different-Id network view: {scan_a:?}"
        );
        assert!(cleanup_plan(&scan_a, true).is_empty());
        let err_a = exec_a
            .clean_egress_residue_item(&live, "bridge", "keglive123")
            .await
            .unwrap_err();
        assert!(
            err_a.contains("egress_residue_scan_incomplete"),
            "fresh pre-repair scan must also fail closed on ID mismatch: {err_a}"
        );
        h_a.abort();

        // Case B: Owned per-slot network `kin-vm-live-net` returning empty bridge MUST mark
        // `unavailable: ["network"]` on BOTH scans so `keglive123` is NOT classified as orphaned!
        let sock_b = tmp.join("docker-b.sock");
        let h_b = spawn_fake_docker_socket(
            &sock_b,
            r#"[{"Id":"net-id-slot-1","Name":"kin-vm-live-net","Driver":"bridge"}]"#.into(),
            r#"{"Id":"net-id-slot-1","Name":"kin-vm-live-net","Driver":"bridge","Labels":{"kin.egress.vm":"vm-live"},"Options":{}}"#.into(),
        )
        .await;
        let exec_b = EgressExec {
            container: None,
            docker: EngineEgressDocker(Arc::new(Engine::unix(&sock_b, ""))),
            host: FakeHostNet,
            procs: SystemHostProcs {
                prefix: Vec::new(),
                proc_root: PathBuf::from("/proc"),
                tool_dir: None,
            },
            project_root: tmp.to_string_lossy().to_string(),
            bin: PathBuf::new(),
            engine_go: false,
            internal_probe_env: false,
            ops: NetOps::default(),
            poll: Duration::from_millis(0),
        };
        let scan_b = exec_b.scan_egress_residue(&live).await;
        assert!(
            scan_b.unavailable.contains(&"network"),
            "initial scan must reject owned kin-<id>-net with empty bridge: {scan_b:?}"
        );
        assert!(cleanup_plan(&scan_b, true).is_empty());
        let err_b = exec_b
            .clean_egress_residue_item(&live, "bridge", "keglive123")
            .await
            .unwrap_err();
        assert!(
            err_b.contains("egress_residue_scan_incomplete"),
            "fresh pre-repair scan must fail closed on kin-<id>-net empty bridge: {err_b}"
        );
        h_b.abort();

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
