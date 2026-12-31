//! The control plane's own status for the cluster page's local board (`local-status.mjs`,
//! `cluster-manager.mjs:1185 localStatus`, C1x).
//!
//! NAT is judged from the outside, as in Node: a directly connected ready node reports the
//! source address it sees for our SSH session (`$SSH_CLIENT`); when that address is on no
//! local interface the control plane is behind NAT, and the same node dials back to it on the
//! panel port (`bash /dev/tcp`) to tell whether the panel is reachable. No third-party service.
//!
//! The pure parts and the Docker / exec sequences are golden-tested (`local_status.json`); the
//! host facts (`/.dockerenv`, interfaces, statfs, mountinfo, the KVM probe) come through
//! [`LocalHost`] so vm2d supplies the real ones ([`SystemLocalHost`]) and tests fake them.

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{Value, json};
use vm2_slot::docker_engine::{DockerConnector, Engine, encode_uri_component};
use vm2_slot::jscompat_local::json::JsValue;

use crate::error::ClusterResult;
use crate::manager::{ClusterManager, js_string};
use crate::node_containers::{docker_info, docker_json};
use crate::node_host::{disk_figures, num_json};
use crate::ssh::session::{SshSession, exec_collect};
use crate::ssh::text::js_trim;

/// `LOCAL_STATUS_TTL_MS`.
pub const LOCAL_STATUS_TTL_MS: i64 = 30_000;
const EXEC_TIMEOUT: Duration = Duration::from_secs(10);
const EXEC_MAX: usize = 1 << 20;

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// ---- pure helpers --------------------------------------------------------------------------

/// `net.isIPv4`.
fn is_ipv4(s: &str) -> bool {
    s.parse::<Ipv4Addr>().is_ok()
}

/// `net.isIPv6` (a `%zone` suffix of `[0-9a-zA-Z-.:]` is accepted, like Node).
fn is_ipv6(s: &str) -> bool {
    let (addr, zone) = match s.split_once('%') {
        Some((a, z)) => (a, Some(z)),
        None => (s, None),
    };
    if let Some(z) = zone {
        if z.is_empty()
            || !z
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.' | b':'))
        {
            return false;
        }
    }
    addr.parse::<Ipv6Addr>().is_ok()
}

/// `parseSshClient(raw)`: `$SSH_CLIENT` = `<client ip> <client port> <server port>`.
pub fn parse_ssh_client(raw: &str) -> Option<String> {
    let ip = js_trim(raw).split(is_js_ws).next().unwrap_or("");
    (is_ipv4(ip) || is_ipv6(ip)).then(|| ip.to_string())
}

fn is_js_ws(c: char) -> bool {
    crate::ssh::text::is_js_space(c) || c == '\u{feff}'
}

/// `canonicalIp(ip)`: lower case; `::ffff:1.2.3.4` compares as `1.2.3.4`.
pub fn canonical_ip(ip: &str) -> String {
    let s = ip.to_lowercase();
    match s.strip_prefix("::ffff:") {
        Some(v4) if is_ipv4(v4) => v4.to_string(),
        _ => s,
    }
}

/// `localAddresses(interfaces)`: every non-internal address, canonical, de-duplicated in order.
pub fn local_addresses(interfaces: &[(String, bool)]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (addr, internal) in interfaces {
        if *internal {
            continue;
        }
        let a = canonical_ip(addr);
        if !out.contains(&a) {
            out.push(a);
        }
    }
    out
}

/// `behindNat(publicIp, addresses)`: `true` / `false`, `null` when not observed.
pub fn behind_nat(public_ip: Option<&str>, addresses: &[String]) -> Value {
    match public_ip.filter(|p| !p.is_empty()) {
        None => Value::Null,
        Some(p) => json!(!addresses.contains(&canonical_ip(p))),
    }
}

/// `containerMemoryUsed(stats)`: usage minus `inactive_file` (cgroup v2) /
/// `total_inactive_file` (v1), never negative; `None` without a numeric usage.
pub fn container_memory_used(stats: &Value) -> Option<f64> {
    let m = stats.get("memory_stats").filter(|m| truthy(m))?;
    let usage = m.get("usage").and_then(Value::as_f64)?;
    let s = m.get("stats");
    let pick = |k: &str| s.and_then(|s| s.get(k)).filter(|v| !v.is_null());
    let inactive = pick("inactive_file")
        .or_else(|| pick("total_inactive_file"))
        .map_or(0.0, js_number);
    let inactive = if inactive.is_nan() { 0.0 } else { inactive };
    Some((usage - inactive).max(0.0))
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        _ => true,
    }
}

/// `Number(v)` for JSON values.
fn js_number(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Null => 0.0,
        Value::String(s) => {
            let t = js_trim(s);
            if t.is_empty() {
                0.0
            } else {
                t.parse::<f64>().unwrap_or(f64::NAN)
            }
        }
        Value::Array(a) if a.is_empty() => 0.0,
        Value::Array(a) if a.len() == 1 => js_number(&a[0]),
        _ => f64::NAN,
    }
}

/// `fs.statfsSync(dir)` figures.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StatFs {
    pub blocks: f64,
    pub bsize: f64,
    pub bfree: f64,
    pub bavail: f64,
}

fn figures(st: &StatFs) -> (Value, Value, Value) {
    disk_figures(
        Some(st.blocks * st.bsize),
        Some((st.blocks - st.bfree) * st.bsize),
        Some(st.bavail * st.bsize),
    )
}

/// `localDisk(dir)` → `{ disk_total, disk_used, disk_pct }` (all `null` when statfs fails).
pub fn local_disk(st: Option<StatFs>) -> Value {
    let (t, u, p) = st
        .as_ref()
        .map_or((Value::Null, Value::Null, Value::Null), figures);
    json!({ "disk_total": t, "disk_used": u, "disk_pct": p })
}

/// mountinfo escapes space, tab, newline and backslash as `\ooo`.
fn unescape_mountinfo(v: &str) -> String {
    let b: Vec<char> = v.chars().collect();
    let mut out = String::with_capacity(v.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == '\\'
            && i + 3 < b.len()
            && b[i + 1..=i + 3].iter().all(|c| ('0'..='7').contains(c))
        {
            let n = b[i + 1..=i + 3]
                .iter()
                .fold(0u32, |acc, c| acc * 8 + (*c as u32 - '0' as u32));
            out.push(char::from_u32(n).unwrap_or('\u{fffd}'));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

fn is_skipped_device(source: &str) -> bool {
    // `/^\/dev\/(loop\d+|sr\d+|cdrom|fd\d+)/` (a prefix match).
    let Some(rest) = source.strip_prefix("/dev/") else {
        return false;
    };
    let digits_after = |p: &str| {
        rest.strip_prefix(p)
            .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))
    };
    digits_after("loop") || digits_after("sr") || rest.starts_with("cdrom") || digits_after("fd")
}

const PSEUDO_FS: [&str; 11] = [
    "tmpfs", "overlay", "devtmpfs", "proc", "sysfs", "cgroup2", "squashfs", "iso9660", "udf",
    "eromfs", "cramfs",
];

/// `localDisks({ platform, readMountinfo, statfs })`: every real block-device mount the control
/// plane sees (`[]` off Linux or when mountinfo is unreadable).
pub fn local_disks(
    linux: bool,
    mountinfo: Option<&str>,
    statfs: &dyn Fn(&str) -> Option<StatFs>,
) -> Vec<Value> {
    if !linux {
        return Vec::new();
    }
    let Some(text) = mountinfo else {
        return Vec::new();
    };
    let mut seen: Vec<String> = Vec::new();
    let mut disks = Vec::new();
    for line in text.split('\n') {
        let Some(sep) = line.find(" - ") else {
            continue;
        };
        let pre: Vec<&str> = js_trim(&line[..sep]).split_whitespace().collect();
        let Some(mount) = pre.get(4).map(|m| unescape_mountinfo(m)) else {
            continue;
        };
        let opts: Vec<&str> = pre.get(5).copied().unwrap_or("").split(',').collect();
        let post: Vec<&str> = js_trim(&line[sep + 3..]).split_whitespace().collect();
        let fstype = post.first().copied().unwrap_or("");
        let Some(source) = post.get(1).map(|s| unescape_mountinfo(s)) else {
            continue;
        };
        if mount.is_empty() || source.is_empty() || !source.starts_with("/dev/") {
            continue;
        }
        if is_skipped_device(&source) {
            continue;
        }
        if mount == "/boot" || mount == "/boot/efi" {
            continue;
        }
        if mount != "/" && opts.contains(&"ro") {
            continue;
        }
        if PSEUDO_FS.contains(&fstype) {
            continue;
        }
        if seen.contains(&source) {
            continue;
        }
        seen.push(source.clone());
        if let Some(st) = statfs(&mount) {
            let (t, u, p) = figures(&st);
            if !t.is_null() {
                disks.push(
                    json!({ "device": source, "mount": mount, "total": t, "used": u, "pct": p }),
                );
            }
        }
    }
    disks
}

// ---- host facts ------------------------------------------------------------------------------

/// What the local board needs from the host vm2d runs on.
pub trait LocalHost: Send + Sync {
    /// `{ host: cfg.host, port: cfg.port }` as configured (JSON values, reported unchanged).
    fn listen(&self) -> (Value, Value);
    /// `VM2API_CONTAINER_NAME`.
    fn container_name(&self) -> Option<String>;
    /// `fs.existsSync('/.dockerenv')`.
    fn in_container(&self) -> bool;
    /// `os.hostname()`.
    fn hostname(&self) -> String;
    /// `os.networkInterfaces()` flattened to `(address, internal)`.
    fn interfaces(&self) -> Vec<(String, bool)>;
    /// `probeLocalKvm({ routing })` → `{ ok, accel, error }`.
    fn kvm(&self) -> BoxFut<'_, Value>;
    /// `fs.statfsSync(path)`.
    fn statfs(&self, path: &str) -> Option<StatFs>;
    /// `KIN_DATA_DIR || process.cwd()` (the disk `localDisk` reports).
    fn data_dir(&self) -> String;
    /// `process.platform === 'linux'`.
    fn linux(&self) -> bool {
        cfg!(target_os = "linux")
    }
    /// `/proc/self/mountinfo` (`None` when unreadable).
    fn mountinfo(&self) -> Option<String>;
    fn now_ms(&self) -> i64;
}

/// The direct, ready node that observes our public address.
#[derive(Clone)]
pub struct Observer {
    pub id: String,
    pub label: Value,
    pub session: Arc<dyn SshSession>,
}

const LOOPBACK: [&str; 3] = ["127.0.0.1", "::1", "localhost"];

/// `controlPlane({ listen, containerName, docker })`.
pub async fn control_plane<C: DockerConnector>(host: &dyn LocalHost, docker: &Engine<C>) -> Value {
    let in_container = host.in_container();
    let (listen_host, listen_port) = host.listen();
    let container = in_container.then(|| {
        host.container_name()
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| host.hostname())
    });
    let mut out = json!({
        "mode": if in_container { "container" } else { "process" },
        "container": container,
        "network_mode": if in_container { Value::Null } else { json!("host") },
        "listen_host": listen_host,
        "listen_port": listen_port,
        "loopback_only": LOOPBACK.contains(&js_string(&listen_host).as_str()),
    });
    let Some(name) = container else {
        return out;
    };
    let path = format!("/containers/{}/json", encode_uri_component(&name));
    out["network_mode"] = match docker_json(docker, &path, Duration::from_secs(30)).await {
        Ok(doc) => doc
            .as_ref()
            .and_then(|d| d.get("HostConfig"))
            .and_then(|h| h.get("NetworkMode"))
            .filter(|m| m.truthy())
            .map_or(Value::Null, vm2_slot::json_bridge::to_serde),
        Err(_) => Value::Null,
    };
    out
}

/// `localDockerStatus(docker)`.
pub async fn local_docker_status<C: DockerConnector>(docker: &Engine<C>) -> Value {
    let run = async {
        let info = docker_info(docker).await?;
        let filter = encode_uri_component(r#"{"label":["kin.vm=1"]}"#);
        let slots = docker_json(
            docker,
            &format!("/containers/json?filters={filter}"),
            Duration::from_secs(30),
        )
        .await?;
        let Some(slots) = slots else {
            return Err(crate::ClusterError::new(
                500,
                "cluster_error",
                "Cannot read properties of null (reading 'length')",
            ));
        };
        // The daemon answers an array; anything else has no `length` (the key drops out of
        // Node's JSON) and counts as no slots.
        let rows: Vec<JsValue> = slots.as_array().cloned().unwrap_or_default();
        let mem = slot_containers_memory(docker, &rows).await;
        let managed_filter = encode_uri_component(r#"{"label":["vm2api.cluster=1"]}"#);
        let managed_containers: usize = docker_json(
            docker,
            &format!("/containers/json?all=1&filters={managed_filter}"),
            Duration::from_secs(10),
        )
        .await
        .ok()
        .flatten()
        .and_then(|arr| arr.as_array().map(Vec::len))
        .unwrap_or(0);
        let mut v = json!({
            "ok": true, "version": info["version"], "running": info["running"],
            "containers": info["containers"], "slots": rows.len(), "slots_mem": mem,
            "managed_containers": managed_containers, "error": null,
        });
        if slots.as_array().is_none() {
            if let Some(o) = v.as_object_mut() {
                o.shift_remove("slots");
            }
        }
        Ok::<_, crate::ClusterError>(v)
    };
    match run.await {
        Ok(v) => v,
        Err(e) => json!({
            "ok": false, "version": null, "running": null, "containers": null, "slots": null,
            "slots_mem": null, "managed_containers": null, "error": e.message,
        }),
    }
}

/// `slotContainersMemory(docker, slots)`: one one-shot stats read per slot (5 s each); any
/// failed read gives `null` rather than an undercount.
async fn slot_containers_memory<C: DockerConnector>(
    docker: &Engine<C>,
    slots: &[JsValue],
) -> Value {
    if slots.is_empty() {
        return json!(0);
    }
    let reads = slots.iter().map(|c| {
        let id = c
            .get("Id")
            .map_or_else(|| "undefined".to_string(), JsValue::to_js_string);
        let path = format!(
            "/containers/{}/stats?stream=false&one-shot=true",
            encode_uri_component(&id)
        );
        async move {
            match docker_json(docker, &path, Duration::from_secs(5)).await {
                Ok(Some(doc)) => container_memory_used(&vm2_slot::json_bridge::to_serde(&doc)),
                _ => None,
            }
        }
    });
    let all = join_all(reads).await;
    if all.iter().any(Option::is_none) {
        return Value::Null;
    }
    num_json(all.into_iter().flatten().sum())
}

/// `Promise.all` over boxed futures (requests start in order, answers keep their slots).
pub(crate) async fn join_all<F: Future>(futs: impl Iterator<Item = F>) -> Vec<F::Output> {
    let mut set: Vec<Pin<Box<F>>> = futs.map(Box::pin).collect();
    let mut out: Vec<Option<F::Output>> = (0..set.len()).map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut pending = false;
        for (i, f) in set.iter_mut().enumerate() {
            if out[i].is_some() {
                continue;
            }
            match f.as_mut().poll(cx) {
                std::task::Poll::Ready(v) => out[i] = Some(v),
                std::task::Poll::Pending => pending = true,
            }
        }
        if pending {
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(())
        }
    })
    .await;
    out.into_iter()
        .map(|o| o.expect("polled to completion"))
        .collect()
}

/// `natStatus({ observer, control, addresses })`.
pub async fn nat_status(
    observer: Option<&Observer>,
    control: &Value,
    addresses: &[String],
) -> Value {
    let mut out = json!({
        "public_ip": null, "observed_via": null, "local_ips": addresses, "behind_nat": null, "inbound": null,
    });
    let Some(ob) = observer else {
        out["note"] = json!("需要一个直连且已连接的节点来观测公网地址");
        return out;
    };
    let seen = exec_collect(
        &*ob.session,
        r#"printf %s "$SSH_CLIENT""#,
        EXEC_TIMEOUT,
        EXEC_MAX,
    )
    .await
    .ok();
    let public_ip = seen.as_ref().and_then(|s| parse_ssh_client(&s.stdout));
    let via = json!({ "id": ob.id, "label": ob.label });
    out["observed_via"] = via;
    let Some(ip) = public_ip else {
        out["note"] = json!("远端没有返回 SSH_CLIENT");
        return out;
    };
    out["public_ip"] = json!(ip);
    out["behind_nat"] = behind_nat(Some(&ip), addresses);
    if control["loopback_only"] == json!(true) {
        out["inbound"] = json!("loopback");
        out["note"] = json!(format!("面板只监听 {}", js_string(&control["listen_host"])));
        return out;
    }
    let Some((target, port, cmd)) = build_nat_probe_cmd(&ip, &control["listen_port"]) else {
        out["inbound"] = Value::Null;
        out["note"] = json!("公网地址或监听端口非法，已拒绝回连探测");
        return out;
    };
    let probe = exec_collect(&*ob.session, &cmd, EXEC_TIMEOUT, EXEC_MAX)
        .await
        .ok();
    let verdict = probe.map(|p| js_trim(&p.stdout).to_string());
    out["inbound"] = match verdict.as_deref() {
        Some(v @ ("open" | "closed")) => json!(v),
        _ => Value::Null,
    };
    out["note"] = match verdict.as_deref() {
        Some(v) if !v.is_empty() => json!(format!("{} 回连 {target}:{port}", js_string(&ob.label))),
        _ => json!("回连探测失败"),
    };
    out
}

/// Strictly validate `ip` (`std::net::IpAddr`) and `port` (`1..=65535`) before interpolating
/// into the remote `bash -c 'exec 3<>/dev/tcp/...'` NAT probe command to prevent command
/// injection via crafted `SSH_CLIENT` or panel port values.
fn build_nat_probe_cmd(ip: &str, listen_port: &Value) -> Option<(String, u16, String)> {
    let parsed_ip = IpAddr::from_str(ip.trim()).ok()?;
    let port_f = js_number(listen_port);
    if !port_f.is_finite() || port_f.fract() != 0.0 || !(1.0..=65535.0).contains(&port_f) {
        return None;
    }
    let port = port_f as u16;
    let target = match parsed_ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    };
    let cmd = format!(
        "timeout 4 bash -c 'exec 3<>/dev/tcp/{parsed_ip}/{port}' 2>/dev/null && echo open || echo closed"
    );
    Some((target, port, cmd))
}

/// `collectLocalStatus({ listen, containerName, observer, docker })`.
pub async fn collect_local_status<C: DockerConnector>(
    host: &dyn LocalHost,
    docker: &Engine<C>,
    observer: Option<&Observer>,
) -> Value {
    let addresses = local_addresses(&host.interfaces());
    let (control, docker_status, kvm) = tokio::join!(
        control_plane(host, docker),
        local_docker_status(docker),
        host.kvm(),
    );
    let nat = nat_status(observer, &control, &addresses).await;
    let disk = local_disk(host.statfs(&host.data_dir()));
    let mi = if host.linux() { host.mountinfo() } else { None };
    let disks = local_disks(host.linux(), mi.as_deref(), &|p| host.statfs(p));
    json!({
        "checked_at": vm2_slot::util::iso_from_ms(host.now_ms()),
        "control": control, "nat": nat, "docker": docker_status, "kvm": kvm,
        "disk": disk, "disks": disks,
    })
}

// ---- the manager's cached view -------------------------------------------------------------

/// `manager.localStatus({ refresh })`: cached 30 s; callers that arrive while a collection
/// runs share its result (Node's `_localInflight`).
pub struct LocalStatus {
    pub mgr: Arc<ClusterManager>,
    pub host: Arc<dyn LocalHost>,
    /// The control plane's own daemon (`localDocker()`).
    pub docker: Engine<vm2_slot::docker_engine::UnixConnector>,
    cache: Mutex<Option<(i64, Value)>>,
    generation: Mutex<u64>,
    inflight: tokio::sync::Mutex<()>,
}

impl LocalStatus {
    pub fn new(mgr: Arc<ClusterManager>, host: Arc<dyn LocalHost>) -> Arc<Self> {
        Self::with_docker(mgr, host, Engine::local(""))
    }

    pub fn with_docker(
        mgr: Arc<ClusterManager>,
        host: Arc<dyn LocalHost>,
        docker: Engine<vm2_slot::docker_engine::UnixConnector>,
    ) -> Arc<Self> {
        Arc::new(Self {
            mgr,
            host,
            docker,
            cache: Mutex::new(None),
            generation: Mutex::new(0),
            inflight: tokio::sync::Mutex::new(()),
        })
    }

    pub async fn get(&self, refresh: bool) -> ClusterResult<Value> {
        let fresh = |c: &Option<(i64, Value)>, now: i64| {
            c.as_ref()
                .filter(|(at, _)| now - at < LOCAL_STATUS_TTL_MS)
                .map(|(_, v)| v.clone())
        };
        if !refresh {
            if let Some(v) = fresh(&self.cache.lock(), self.host.now_ms()) {
                return Ok(v);
            }
        }
        let started = *self.generation.lock();
        let _g = self.inflight.lock().await;
        if *self.generation.lock() != started {
            // A collection finished while we waited: share it, like joining `_localInflight`.
            if let Some((_, v)) = self.cache.lock().clone() {
                return Ok(v);
            }
        }
        if !refresh {
            if let Some(v) = fresh(&self.cache.lock(), self.host.now_ms()) {
                return Ok(v);
            }
        }
        let observer = pick_observer(&self.mgr).await?;
        let status = collect_local_status(&*self.host, &self.docker, observer.as_ref()).await;
        *self.cache.lock() = Some((self.host.now_ms(), status.clone()));
        *self.generation.lock() += 1;
        Ok(status)
    }
}

/// `_natObserverAsync()`: the first node (repo order) without a jump host whose link is ready —
/// a jumped node would report the jump host as `SSH_CLIENT`.
pub async fn pick_observer(mgr: &ClusterManager) -> ClusterResult<Option<Observer>> {
    for node in mgr.repo.list().await? {
        if node.jump_node_id().is_some() {
            continue;
        }
        let id = node.id();
        if let Some(conn) = mgr.link(&id).and_then(|l| l.conn()) {
            return Ok(Some(Observer {
                id,
                label: node.0.get("label").cloned().unwrap_or(Value::Null),
                session: conn.session.clone(),
            }));
        }
    }
    Ok(None)
}

// ---- the real host -------------------------------------------------------------------------

/// [`LocalHost`] over this machine (vm2d passes the configured listen address, container name,
/// data dir and its KVM probe).
pub struct SystemLocalHost {
    pub listen_host: Value,
    pub listen_port: Value,
    pub container_name: Option<String>,
    pub data_dir: String,
    pub kvm: Arc<dyn Fn() -> BoxFut<'static, Value> + Send + Sync>,
}

impl LocalHost for SystemLocalHost {
    fn listen(&self) -> (Value, Value) {
        (self.listen_host.clone(), self.listen_port.clone())
    }
    fn container_name(&self) -> Option<String> {
        self.container_name.clone()
    }
    fn in_container(&self) -> bool {
        std::path::Path::new(concat!("/", ".dockerenv")).exists()
    }
    fn hostname(&self) -> String {
        system_hostname()
    }
    fn interfaces(&self) -> Vec<(String, bool)> {
        system_interfaces()
    }
    fn kvm(&self) -> BoxFut<'_, Value> {
        (self.kvm)()
    }
    fn statfs(&self, path: &str) -> Option<StatFs> {
        system_statfs(path)
    }
    fn data_dir(&self) -> String {
        self.data_dir.clone()
    }
    fn mountinfo(&self) -> Option<String> {
        std::fs::read_to_string(concat!("/proc", "/self/mountinfo")).ok()
    }
    fn now_ms(&self) -> i64 {
        use vm2_slot::util::Clock;
        vm2_slot::util::SystemClock.now_ms()
    }
}

/// `os.hostname()`.
pub fn system_hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is writable for its full length; gethostname NUL-terminates on success.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return String::new();
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// `fs.statfsSync(path)`.
#[allow(clippy::unnecessary_cast)]
pub fn system_statfs(path: &str) -> Option<StatFs> {
    let c = std::ffi::CString::new(path).ok()?;
    // SAFETY: zeroed statfs is a valid out-parameter; `c` is a NUL-terminated path.
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statfs(c.as_ptr(), &mut s) };
    if rc != 0 {
        return None;
    }
    Some(StatFs {
        blocks: s.f_blocks as f64,
        bsize: s.f_bsize as f64,
        bfree: s.f_bfree as f64,
        bavail: s.f_bavail as f64,
    })
}

/// `os.networkInterfaces()` flattened: IPv4 and IPv6 addresses of interfaces that are up and
/// running (libuv's filter), `internal` = loopback.
pub fn system_interfaces() -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `head` with a list freed below with freeifaddrs.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return out;
    }
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: `cur` walks the list getifaddrs returned; entries stay valid until freeifaddrs.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        let flags = ifa.ifa_flags as libc::c_int;
        if ifa.ifa_addr.is_null() || flags & libc::IFF_UP == 0 || flags & libc::IFF_RUNNING == 0 {
            continue;
        }
        let internal = flags & libc::IFF_LOOPBACK != 0;
        // SAFETY: ifa_addr is non-null; the family says which sockaddr it is.
        let family = i32::from(unsafe { (*ifa.ifa_addr).sa_family });
        if family == libc::AF_INET {
            // SAFETY: AF_INET → sockaddr_in.
            let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
            let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
            out.push((ip.to_string(), internal));
        } else if family == libc::AF_INET6 {
            // SAFETY: AF_INET6 → sockaddr_in6.
            let sin6 = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
            let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
            out.push((ip.to_string(), internal));
        }
    }
    // SAFETY: `head` came from getifaddrs.
    unsafe { libc::freeifaddrs(head) };
    out
}

#[cfg(test)]
mod nat_probe_security_tests {
    use super::*;

    #[test]
    fn build_nat_probe_cmd_accepts_valid_ipv4_and_ipv6() {
        let (target4, port4, cmd4) =
            build_nat_probe_cmd("203.0.113.10", &json!(8787)).expect("valid ipv4");
        assert_eq!(target4, "203.0.113.10");
        assert_eq!(port4, 8787);
        assert_eq!(
            cmd4,
            "timeout 4 bash -c 'exec 3<>/dev/tcp/203.0.113.10/8787' 2>/dev/null && echo open || echo closed"
        );

        let (target6, port6, cmd6) =
            build_nat_probe_cmd("2001:db8::1", &json!("443")).expect("valid ipv6");
        assert_eq!(target6, "[2001:db8::1]");
        assert_eq!(port6, 443);
        assert_eq!(
            cmd6,
            "timeout 4 bash -c 'exec 3<>/dev/tcp/2001:db8::1/443' 2>/dev/null && echo open || echo closed"
        );
    }

    #[test]
    fn build_nat_probe_cmd_rejects_injection_and_invalid_ports() {
        for bad_ip in [
            "1.2.3.4'; id; #",
            "1.2.3.4$(whoami)",
            "fe80::1%eth0",
            "127.0.0.1/80;id",
            "",
            "not-an-ip",
        ] {
            assert!(
                build_nat_probe_cmd(bad_ip, &json!(8080)).is_none(),
                "must reject invalid/malicious ip: {bad_ip}"
            );
        }

        for bad_port in [
            json!(0),
            json!(-1),
            json!(65536),
            json!(8080.5),
            json!("8080; id"),
            json!(null),
        ] {
            assert!(
                build_nat_probe_cmd("203.0.113.10", &bad_port).is_none(),
                "must reject invalid port: {bad_port}"
            );
        }
    }

    struct FakeDocker {
        responses: Arc<dyn Fn(&str) -> String + Send + Sync>,
    }

    impl DockerConnector for FakeDocker {
        type Io = tokio::io::DuplexStream;

        async fn connect(&self) -> Result<Self::Io, vm2_slot::docker_engine::EngineError> {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (client, mut server) = tokio::io::duplex(64 * 1024);
            let responder = Arc::clone(&self.responses);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = server.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("");
                let body = (responder)(path);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = server.write_all(resp.as_bytes()).await;
                let _ = server.shutdown().await;
            });
            Ok(client)
        }
    }

    #[tokio::test]
    async fn local_docker_status_counts_managed_cluster_containers() {
        let docker = Engine::new(
            FakeDocker {
                responses: Arc::new(|path| {
                    if path == "/info" {
                        r#"{"ServerVersion":"27.0.0","Containers":3,"ContainersRunning":2}"#.into()
                    } else if path.contains("vm2api.cluster") {
                        r#"[{"Id":"c1"},{"Id":"c2"}]"#.into()
                    } else if path.starts_with("/containers/json") {
                        r#"[{"Id":"s1"}]"#.into()
                    } else if path.contains("/stats") {
                        r#"{"memory_stats":{"usage":1024,"stats":{"inactive_file":24}}}"#.into()
                    } else {
                        "{}".into()
                    }
                }),
            },
            "127.0.0.1",
        );
        let status = local_docker_status(&docker).await;
        assert_eq!(status["ok"], json!(true));
        assert_eq!(status["slots"], json!(1));
        assert_eq!(status["managed_containers"], json!(2));
    }
}
