//! Plain KVM machines: a container that runs QEMU on a disk of its own (a named volume).
//!
//! The machine is what QEMU makes it: no serial number, model, UUID or MAC is set anywhere, and
//! there is no way to ask for one. The container has no privilege beyond the mapped `/dev/kvm`;
//! `assets/plain-kvm/plain-kvm` opens the device as root and hands the descriptor to an ordinary
//! user, so the device's mode and group on the host do not matter and are never changed.

use super::*;
use crate::node_images::{build_image, image_present};
use crate::slot_image::{PayloadData, PayloadFile, write_tar};
use base64::Engine as _;
use sha2::{Digest, Sha256};
use vm2_slot::docker_engine::{ExecSpec, docker_message};

pub(super) const LABEL_OS: &str = "vm2api.machine.os";
/// The name as the operator gave it: a disk left without its container still says whose it was.
pub(super) const LABEL_NAME: &str = "vm2api.machine.name";
const LABEL_CACHE: &str = "vm2api.machine.cache";

const DOCKERFILE: &str = include_str!("../../assets/plain-kvm/Dockerfile");
pub(super) const SCRIPT: &str = include_str!("../../assets/plain-kvm/plain-kvm");
/// The runtime's own base image, so probing a host downloads nothing it would not need anyway.
const PROBE_IMAGE: &str = "debian:13-slim";

/// `<prefix><machine id>`: the volume with a machine's disk.
pub(super) const VOLUME_PREFIX: &str = "vm2api-machine-";
/// The verified system images of a host, shared by its machines (each owns a full copy).
const CACHE_VOLUME: &str = "vm2api-machines-cache";
const DISK_DIR: &str = "/vm";

const DEVICE: &str = concat!("/dev", "/kvm");
const SSH: &str = "22/tcp";
/// Clear of the slots' ports (20000 and up) and of the ephemeral range.
const SSH_PORTS: std::ops::Range<u32> = 12_200..13_000;
/// What QEMU itself needs on top of the guest's memory.
const OVERHEAD_MB: f64 = 256.0;
/// How long a guest has to shut down before it is cut off.
const STOP_SECONDS: u32 = 90;
/// What the container ends with when the guest did not shut down in time, whether the script cut it
/// off or Docker did.
const CUT_OFF: i64 = 137;
/// A helper that did not say how it ended: what it worked on may be half done.
const UNCLEAR: &str = "helper_unclear";
const GIB: f64 = 1024.0 * MIB;
const MIN_MEMORY_MB: f64 = 512.0;
const MIN_DISK_GB: f64 = 5.0;
/// A stalled download gives up by itself; this only bounds the whole preparation.
const PREPARE_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a host that can run KVM is not asked again. One that cannot is asked every time.
const PROBE_TTL: Duration = Duration::from_secs(5 * 60);
/// Guest figures older than this are not shown (it reports every 5 seconds).
const GUEST_STALE_SECONDS: f64 = 30.0;

pub(super) struct System {
    id: &'static str,
    sums_tool: &'static str,
    sums_url: &'static str,
    image_url: &'static str,
}

/// Official cloud images only; the operator cannot name another address.
pub(super) const SYSTEMS: [System; 2] = [
    System {
        id: "debian-12",
        sums_tool: "sha512sum",
        sums_url: "https://cloud.debian.org/images/cloud/bookworm/latest/SHA512SUMS",
        image_url: "https://cloud.debian.org/images/cloud/bookworm/latest/debian-12-genericcloud-amd64.qcow2",
    },
    System {
        id: "ubuntu-24.04",
        sums_tool: "sha256sum",
        sums_url: "https://cloud-images.ubuntu.com/releases/noble/release/SHA256SUMS",
        image_url: "https://cloud-images.ubuntu.com/releases/noble/release/ubuntu-24.04-server-cloudimg-amd64.img",
    },
];

/// What the host has, for a virtual machine.
#[derive(Clone, Copy, Debug)]
pub(super) struct KvmHost {
    pub totals: HostTotals,
    pub disk_bytes: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct KvmSize {
    pub cpus: f64,
    pub memory_mb: f64,
    pub disk_gb: f64,
}

/// Validates `{ cpus, memory_mb, disk_gb }`; `disk_now` = the disk of an existing machine.
pub(super) fn kvm_size(
    body: &Value,
    host: &KvmHost,
    disk_now: Option<f64>,
) -> ClusterResult<KvmSize> {
    let max_mb = (host.totals.mem_bytes / MIB).floor() - OVERHEAD_MB;
    let max_gb = (host.disk_bytes / GIB).floor();
    let cpus = bounded(body, "cpus", "CPU ", (1.0, host.totals.cpus.floor()), true)?;
    let memory = bounded(
        body,
        "memory_mb",
        "内存（MB）",
        (MIN_MEMORY_MB, max_mb),
        true,
    )?;
    let disk = bounded(body, "disk_gb", "磁盘（GB）", (MIN_DISK_GB, max_gb), true)?;
    let (Some(cpus), Some(memory_mb), Some(disk_gb)) = (cpus, memory, disk) else {
        return Err(bad("invalid_size", "CPU、内存和磁盘都要填"));
    };
    if let Some(now) = disk_now.filter(|now| disk_gb < *now) {
        return Err(bad(
            "invalid_size",
            format!("磁盘只能扩大，不能缩小（现在是 {now} GB）"),
        ));
    }
    Ok(KvmSize {
        cpus,
        memory_mb,
        disk_gb,
    })
}

/// The container's limits: the guest's memory plus QEMU's own.
fn kvm_limits(size: &KvmSize) -> Map<String, Value> {
    limits(&Size {
        cpus: Some(size.cpus),
        memory_mb: Some(size.memory_mb + OVERHEAD_MB),
    })
}

/// The guest's memory, from the container's limit.
pub(super) fn guest_memory(limit: f64) -> f64 {
    limit - OVERHEAD_MB * MIB
}

/// Exactly one OpenSSH public key, as `ssh-keygen` prints it.
pub(super) fn ssh_key(body: &Value) -> ClusterResult<String> {
    const KINDS: [&str; 7] = [
        "ssh-ed25519",
        "ssh-rsa",
        "ecdsa-sha2-nistp256",
        "ecdsa-sha2-nistp384",
        "ecdsa-sha2-nistp521",
        "sk-ssh-ed25519@openssh.com",
        "sk-ecdsa-sha2-nistp256@openssh.com",
    ];
    let line = js_trim(body.get("ssh_key").and_then(Value::as_str).unwrap_or(""));
    let mut parts = line.split(' ');
    let (kind, data) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let raw = base64::engine::general_purpose::STANDARD
        .decode(data)
        .unwrap_or_default();
    // The key's own first field names its kind.
    let named = raw
        .get(..4)
        .map(|n| u32::from_be_bytes([n[0], n[1], n[2], n[3]]) as usize)
        .and_then(|n| raw.get(4..4usize.checked_add(n)?));
    let ok = line.len() <= 8192
        && !line.chars().any(char::is_control)
        && KINDS.contains(&kind)
        && named == Some(kind.as_bytes());
    if !ok {
        return Err(bad(
            "invalid_ssh_key",
            "SSH 公钥不对：贴 .pub 文件里的那一行，例如 ssh-ed25519 AAAA…",
        ));
    }
    Ok(line.to_string())
}

fn system(body: &Value) -> ClusterResult<&'static System> {
    let id = body.get("os").and_then(Value::as_str).unwrap_or("");
    SYSTEMS
        .iter()
        .find(|s| s.id == id)
        .ok_or_else(|| bad("invalid_os", "没有这个系统，请选 Debian 12 或 Ubuntu 24.04"))
}

/// `vm2api-plain-kvm:<hash of what it is built from>`: a changed runtime is a new image, and the
/// machines made with the old one keep it.
fn runtime_image() -> String {
    let mut h = Sha256::new();
    h.update(DOCKERFILE);
    h.update(SCRIPT);
    format!("vm2api-plain-kvm:{}", &hex::encode(h.finalize())[..12])
}

fn volume_mount(id: &str, labels: &Value) -> Value {
    json!({ "Type": "volume", "Source": format!("{VOLUME_PREFIX}{id}"), "Target": DISK_DIR,
        "VolumeOptions": { "Labels": labels } })
}

fn device() -> Value {
    json!([{ "PathOnHost": DEVICE, "PathInContainer": DEVICE, "CgroupPermissions": "rw" }])
}

/// The create request of a KVM machine. Name and extra ports go through the cluster page's checks.
pub(super) fn kvm_spec(
    id: &str,
    body: &Value,
    system: &System,
    size: &KvmSize,
    ssh_port: u32,
) -> ClusterResult<CreateSpec> {
    let mut spec = build_create_spec(&json!({
        "image": runtime_image(), "name": body.get("name"), "ports": body.get("ports"),
    }))?;
    let name = spec
        .name
        .get_or_insert_with(|| format!("{}-{}", system.id, &id[..4]))
        .clone();
    let labels = json!({ LABEL_KIND: "kvm", LABEL_ID: id, LABEL_OS: system.id, LABEL_NAME: name });
    if spec.body["HostConfig"]["PortBindings"].get(SSH).is_some() {
        return Err(bad("invalid_port", "22 端口已经留给 SSH 登录，不用再映射"));
    }
    spec.body["ExposedPorts"][SSH] = json!({});
    spec.body["HostConfig"]["PortBindings"][SSH] =
        json!([{ "HostIp": "", "HostPort": ssh_port.to_string() }]);
    let mut ports: Vec<String> = spec.body["ExposedPorts"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, _)| k.clone())
        .collect();
    ports.sort();
    let forwards: Vec<String> = ports
        .iter()
        .filter_map(|p| p.split_once('/'))
        .map(|(port, proto)| format!("{proto}:{port}"))
        .collect();
    spec.body["Cmd"] = json!(["run"]);
    spec.body["Env"] = json!([
        format!("FORWARDS={}", forwards.join(" ")),
        format!("OVERHEAD_MB={OVERHEAD_MB}"),
        format!("STOP_SECONDS={STOP_SECONDS}"),
    ]);
    spec.body["StopTimeout"] = json!(STOP_SECONDS);
    let host = &mut spec.body["HostConfig"];
    host["Devices"] = device();
    host["CapDrop"] = json!(["ALL"]);
    // Only to become the ordinary user QEMU runs as.
    host["CapAdd"] = json!(["SETUID", "SETGID"]);
    host["SecurityOpt"] = json!(["no-new-privileges"]);
    // The machine reads its size from its own cgroup.
    host["CgroupnsMode"] = json!("private");
    // The serial console goes to the log for as long as the machine lives.
    host["LogConfig"] =
        json!({ "Type": "json-file", "Config": { "max-size": "10m", "max-file": "2" } });
    host["Mounts"] = json!([volume_mount(id, &labels)]);
    for (k, v) in kvm_limits(size) {
        host[k] = v;
    }
    spec.body["Labels"] = labels;
    Ok(spec)
}

/// A helper on a machine's disk (`prepare` / `grow`): an ordinary user, no device, no capability.
/// Only `prepare` gets the shared images.
fn helper_body(image: &str, id: &str, command: &str, env: Vec<String>) -> Value {
    let mut mounts = vec![json!({
        "Type": "volume", "Source": format!("{VOLUME_PREFIX}{id}"), "Target": DISK_DIR,
    })];
    if command == "prepare" {
        mounts.push(json!({
            "Type": "volume", "Source": CACHE_VOLUME, "Target": "/images",
            "VolumeOptions": { "Labels": { LABEL_CACHE: "1" } },
        }));
    }
    json!({
        "Image": image, "Cmd": [command], "User": "vm", "Env": env,
        "Labels": { LABEL_KIND: HELPER, LABEL_ID: id },
        "HostConfig": {
            "CapDrop": ["ALL"], "SecurityOpt": ["no-new-privileges"], "Mounts": mounts,
        },
    })
}

/// What `prepare` needs. cloud-init reads JSON as YAML; the login is the image's own default user.
fn prepare_env(system: &System, id: &str, name: &str, key: &str, size: &KvmSize) -> Vec<String> {
    let host: String = name
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let host = host.trim_matches('-');
    let user_data = json!({ "hostname": host, "ssh_authorized_keys": [key], "ssh_pwauth": false });
    vec![
        format!("OS={}", system.id),
        format!("IMAGE_URL={}", system.image_url),
        format!("SUMS_URL={}", system.sums_url),
        format!("SUMS_TOOL={}", system.sums_tool),
        format!("DISK_GB={}", size.disk_gb),
        format!("USER_DATA=#cloud-config\n{user_data}\n"),
        format!(
            "META_DATA={}",
            json!({ "instance-id": id, "local-hostname": host })
        ),
    ]
}

/// The output of `plain-kvm status`: whether SSH answers, and the bytes the guest itself says are
/// available. `None` = not known.
pub(super) fn guest_status(text: &str) -> (Option<bool>, Option<f64>) {
    let docs: Vec<Value> = text
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let first = docs.first();
    let ssh = first.and_then(|d| d.get("ssh")?.as_bool());
    let now = first.and_then(|d| d.get("now")?.as_f64());
    let free = docs.iter().find_map(|d| {
        let r = d.get("return")?;
        let at = r.get("last-update")?.as_f64()?;
        // The balloon's "not reported" is the largest u64.
        let free = r.pointer("/stats/stat-available-memory")?.as_u64()?;
        (at > 0.0 && now? - at <= GUEST_STALE_SECONDS && free != u64::MAX).then_some(free as f64)
    });
    (ssh, free)
}

fn unavailable(reason: impl Into<String>) -> ClusterError {
    ClusterError::new(409, "kvm_unavailable", reason)
}

/// Whether this host can run a KVM machine, and what it has. The answer comes from a container
/// with the device mapped, the way a machine will use it — not from the panel's own access.
async fn kvm_host(docker: &HostEngine) -> ClusterResult<KvmHost> {
    let info = docker_info(docker).await?;
    let arch = info.get("arch").and_then(Value::as_str).unwrap_or("");
    if !matches!(arch, "x86_64" | "amd64") {
        return Err(unavailable(format!(
            "KVM 虚拟机只支持 amd64 宿主机，这台是 {}",
            if arch.is_empty() {
                "未知架构"
            } else {
                arch
            }
        )));
    }
    let totals = totals_of(&info)?;
    ensure_image(docker, PROBE_IMAGE, &mut |_| {}).await?;
    // Its own task: a closed page must not leave the probe's container behind.
    let docker = docker.clone();
    let disk_bytes = tokio::spawn(async move { probe(&docker).await })
        .await
        .map_err(|e| ClusterError::new(500, "kvm_probe_failed", e.to_string()))??;
    Ok(KvmHost { totals, disk_bytes })
}

/// Opens `/dev/kvm` in a throwaway container; → the size of the filesystem Docker lives on.
async fn probe(docker: &HostEngine) -> ClusterResult<f64> {
    let script = format!("exec 3<>{DEVICE} && df -B1 --output=size / | tail -n1");
    let body = json!({
        "Image": PROBE_IMAGE, "Entrypoint": ["bash", "-c", script], "Cmd": [], "NetworkDisabled": true,
        "HostConfig": { "Devices": device(), "CapDrop": ["ALL"], "SecurityOpt": ["no-new-privileges"] },
    });
    let (code, out) = run_helper(docker, &body, PROBE_TIMEOUT, &mut |_| {})
        .await
        .map_err(|e| {
            if e.message.contains(DEVICE) {
                unavailable("这台宿主机没有 /dev/kvm：CPU 虚拟化没打开，或 kvm 模块没加载")
            } else {
                e
            }
        })?;
    if code != 0 {
        return Err(unavailable(format!(
            "这台宿主机的 /dev/kvm 打不开：{}",
            out.last().map_or("没有说明原因", String::as_str)
        )));
    }
    out.last()
        .and_then(|l| js_trim(l).parse::<f64>().ok())
        .filter(|n| *n > 0.0)
        .ok_or_else(|| ClusterError::new(502, "docker_api_error", "读不到宿主机的磁盘总量"))
}

/// Runs a throwaway container to its end and removes it in every case → its exit code and last
/// lines. `on_lines` sees the output while it runs. A read of its state that fails is tried again
/// until `timeout`: it may be in the middle of writing a disk. The error is [`UNCLEAR`] when it
/// started, or may have, and its end was not seen.
async fn run_helper(
    docker: &HostEngine,
    body: &Value,
    timeout: Duration,
    on_lines: &mut (dyn FnMut(&[String]) + Send),
) -> ClusterResult<(i64, Vec<String>)> {
    let name = format!("vm2api-machine-helper-{}", new_id()?);
    let id = docker
        .create_container(&name, &to_js(body))
        .await
        .map_err(engine_err)?;
    let run = async {
        docker
            .container_action(&id, "start", None)
            .await
            .map_err(|e| match e.is_unreachable() {
                true => ClusterError::new(e.status, UNCLEAR, e.message),
                false => engine_err(e),
            })?;
        let mut pause = Duration::from_millis(200);
        loop {
            tokio::time::sleep(pause).await;
            pause = Duration::from_secs(1);
            let doc = match docker.inspect_container(&id).await {
                Ok(Some(doc)) => to_serde(&doc),
                Ok(None) => {
                    return Err(ClusterError::new(502, UNCLEAR, "准备用的容器被删掉了"));
                }
                Err(e) => {
                    tracing::warn!(target: "machines", container = %id, "helper not read: {}", e.message);
                    continue;
                }
            };
            // Read after the state: a finished container's output is complete.
            let lines = last_lines(docker, &id, 20, Some(false)).await;
            on_lines(&lines);
            if doc.pointer("/State/Running").and_then(Value::as_bool) != Some(true) {
                let code = doc.pointer("/State/ExitCode").and_then(Value::as_i64);
                return Ok((code.unwrap_or(-1), lines));
            }
        }
    };
    let out = tokio::time::timeout(timeout, run)
        .await
        .unwrap_or_else(|_| Err(ClusterError::new(504, UNCLEAR, "等太久了，已停止")));
    if let Err(e) = docker.remove_container(&id, true, true).await {
        tracing::warn!(target: "machines", container = %id, "helper not removed: {}", e.message);
    }
    out
}

/// `prepare` / `grow` on a machine's disk, with its `@step` lines as the job's step.
async fn disk_job(docker: &HostEngine, body: &Value, step: &Step) -> ClusterResult<()> {
    let show = step.clone();
    let (code, lines) = run_helper(docker, body, PREPARE_TIMEOUT, &mut |lines| {
        if let Some(s) = lines.iter().rev().find_map(|l| l.strip_prefix("@step ")) {
            show.set(s);
        }
    })
    .await?;
    if code == 0 {
        return Ok(());
    }
    let why = lines
        .iter()
        .rev()
        .find_map(|l| l.strip_prefix("@fail "))
        .or(lines.last().map(String::as_str))
        .unwrap_or("没有说明原因");
    // The script's own `fail` ends with 1. Anything else (killed, say) cut it short somewhere.
    Err(match code {
        1 => ClusterError::new(502, "machine_disk_failed", why),
        _ => ClusterError::new(502, UNCLEAR, format!("{why}（退出码 {code}）")),
    })
}

/// Refuses a volume that only has the name of the shared image cache. None yet is fine: the
/// helper's mount makes it, with the label.
async fn own_cache(docker: &HostEngine) -> ClusterResult<()> {
    match volume(docker, CACHE_VOLUME).await? {
        Some(doc) if label(&doc, LABEL_CACHE) != Some("1") => Err(ClusterError::new(
            409,
            "cache_not_ours",
            format!(
                "数据卷 {CACHE_VOLUME} 不是「机器」页创建的，不能用来放系统镜像。请改名或删掉它再试"
            ),
        )),
        _ => Ok(()),
    }
}

async fn ensure_runtime(docker: &HostEngine, lock: &BuildLock, step: &Step) -> ClusterResult<()> {
    step.set("检查 KVM 运行环境");
    let tag = runtime_image();
    // Two first machines at once build it once.
    let _one = lock.lock().await;
    if image_present(docker, &tag).await? {
        return Ok(());
    }
    step.set("构建 KVM 运行环境（这台宿主机第一次用，要几分钟）");
    let file = |name: &str, mode: u32, text: &str| PayloadFile {
        name: name.into(),
        mode,
        data: PayloadData::Body(text.as_bytes().to_vec()),
    };
    let files = [
        file("Dockerfile", 0o644, DOCKERFILE),
        file("plain-kvm", 0o755, SCRIPT),
    ];
    let mut tar = Vec::new();
    write_tar(&files, 0, &mut tar).await?;
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    // The channel holds one piece: this never waits.
    let _ = tx.send(Ok(tar)).await;
    drop(tx);
    build_image(docker, &tag, rx, &mut |_| {}).await
}

fn host_ports(doc: &Value) -> Vec<u32> {
    doc.pointer("/HostConfig/PortBindings")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .flat_map(|(_, hosts)| hosts.as_array().into_iter().flatten())
        .filter_map(|h| h.get("HostPort")?.as_str()?.parse().ok())
        .collect()
}

pub(super) fn ssh_port(inspect: &Value) -> Option<u32> {
    let path = "/HostConfig/PortBindings/22~1tcp/0/HostPort";
    inspect.pointer(path)?.as_str()?.parse().ok()
}

/// A port for SSH nobody has: not published now, and not kept by a machine that is switched off.
async fn free_port(docker: &HostEngine, taken: &[u32]) -> ClusterResult<u32> {
    let all = docker_json(docker, "/containers/json?all=1", LIST_TIMEOUT).await?;
    let all = all.as_ref().map(to_serde).unwrap_or(Value::Null);
    let rows = all.as_array().cloned().unwrap_or_default();
    let mut used = taken.to_vec();
    used.extend(rows.iter().flat_map(|r| {
        let ports = r.get("Ports").and_then(Value::as_array);
        let public = |p: &Value| -> Option<u32> { p.get("PublicPort")?.as_u64()?.try_into().ok() };
        ports.into_iter().flatten().filter_map(public)
    }));
    let machines: Vec<Value> = rows.into_iter().filter(is_machine).collect();
    for doc in each(&machines, INSPECT_TIMEOUT, |r| inspect_row(docker, r)).await {
        let doc = doc.ok_or_else(|| {
            ClusterError::new(
                502,
                "docker_api_error",
                "读不到其他机器占用的端口，稍后再试",
            )
        })?;
        used.extend(host_ports(&doc));
    }
    SSH_PORTS
        .clone()
        .find(|p| !used.contains(p))
        .ok_or_else(|| ClusterError::new(409, "no_free_port", "没有空闲的 SSH 端口了"))
}

/// The disk's size in GB, from the note next to it (readable whether or not the machine runs).
pub(super) async fn disk_gb(docker: &HostEngine, container: &str) -> Option<f64> {
    let path = format!(
        "/containers/{}/archive?path={DISK_DIR}/disk-gb",
        encode_uri_component(container)
    );
    let res = docker
        .request("GET", &path, None, INSPECT_TIMEOUT)
        .await
        .ok()?;
    // A tar with one small file: its header, then the digits.
    let digits = res.body.get(512..).filter(|_| res.status == 200)?;
    let text: String = digits
        .iter()
        .take_while(|b| b.is_ascii_digit())
        .map(|b| char::from(*b))
        .collect();
    text.parse().ok()
}

/// Asks the machine itself: whether SSH answers, and how much memory the guest still has.
pub(super) async fn guest(docker: &HostEngine, id: &str) -> (Option<bool>, Option<f64>) {
    let spec = ExecSpec {
        cmd: vec!["plain-kvm".into(), "status".into()],
        user: "vm".into(),
        ..ExecSpec::default()
    };
    // Shorter than the whole reading: a guest that hangs does not take the host's figures with it.
    let timeout = USAGE_TIMEOUT - Duration::from_secs(1);
    match docker.exec_capture(id, &spec, timeout, 64 * 1024).await {
        Ok(out) => guest_status(&out.stdout_text()),
        Err(_) => (None, None),
    }
}

async fn volume(docker: &HostEngine, name: &str) -> ClusterResult<Option<Value>> {
    let path = format!("/volumes/{}", encode_uri_component(name));
    let res = docker
        .request("GET", &path, None, INSPECT_TIMEOUT)
        .await
        .map_err(engine_err)?;
    match res.status {
        200 => Ok(res.json().as_ref().map(to_serde)),
        404 => Ok(None),
        _ => Err(ClusterError::new(
            502,
            "docker_api_error",
            docker_message(&res),
        )),
    }
}

/// `None` = already gone. A volume that is not the disk of machine `id` is refused.
async fn own_volume(docker: &HostEngine, name: &str, id: &str) -> ClusterResult<Option<Value>> {
    let Some(doc) = volume(docker, name).await? else {
        return Ok(None);
    };
    if label(&doc, LABEL_KIND) != Some("kvm") || label(&doc, LABEL_ID) != Some(id) {
        return Err(ClusterError::new(
            403,
            "not_a_machine",
            format!("数据卷 {name} 不是这台机器的，没有删除任何东西"),
        ));
    }
    Ok(Some(doc))
}

/// Deletes a machine's disk after checking once more that it is that machine's.
pub(super) async fn remove_disk(docker: &HostEngine, name: &str, id: &str) -> ClusterResult<()> {
    if own_volume(docker, name, id).await?.is_none() {
        return Ok(());
    }
    let path = format!("/volumes/{}", encode_uri_component(name));
    let res = docker
        .request("DELETE", &path, None, Duration::from_secs(60))
        .await
        .map_err(engine_err)?;
    match res.status {
        200 | 204 | 404 => Ok(()),
        _ => Err(ClusterError::new(
            502,
            "docker_api_error",
            format!("删不掉数据卷：{}", docker_message(&res)),
        )),
    }
}

/// The machines' disks that have no container (a create or delete cut short), as list rows.
pub(super) async fn stray_disks(docker: &HostEngine, known: &[&str]) -> Vec<Value> {
    let filters = encode_uri_component(&json!({ "label": [LABEL_KIND] }).to_string());
    let path = format!("/volumes?filters={filters}");
    let doc = match docker_json(docker, &path, LIST_TIMEOUT).await {
        Ok(doc) => doc.as_ref().map(to_serde).unwrap_or(Value::Null),
        Err(e) => {
            tracing::warn!(target: "machines", "volumes not listed: {}", e.message);
            Value::Null
        }
    };
    doc.get("Volumes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|v| label(v, LABEL_ID).is_some_and(|id| !known.contains(&id)))
        .map(|v| {
            json!({ "Id": v.get("Name"), "Names": [label(v, LABEL_NAME)], "State": "created",
                "Labels": v.get("Labels") })
        })
        .collect()
}

pub(super) type BuildLock = tokio::sync::Mutex<()>;

impl Machines {
    async fn kvm_host(&self, host: &str, docker: &HostEngine) -> ClusterResult<KvmHost> {
        let known = self.kvm_hosts.lock().get(host).copied();
        if let Some((at, h)) = known
            && at.elapsed() < PROBE_TTL
        {
            return Ok(h);
        }
        let h = kvm_host(docker).await?;
        self.kvm_hosts
            .lock()
            .insert(host.to_string(), (Instant::now(), h));
        Ok(h)
    }

    /// `{ ok, reason, disk_total }`: whether KVM machines can be made on this host.
    pub async fn kvm(&self, host: &str) -> ClusterResult<Value> {
        let docker = self.engine(host).await?;
        match self.kvm_host(host, &docker).await {
            Ok(h) => Ok(json!({ "ok": true, "reason": null, "disk_total": h.disk_bytes })),
            Err(e) if e.code == "kvm_unavailable" => {
                Ok(json!({ "ok": false, "reason": e.message, "disk_total": null }))
            }
            Err(e) => Err(e),
        }
    }

    pub(super) async fn create_kvm(
        self: &Arc<Self>,
        host: &str,
        body: &Value,
    ) -> ClusterResult<Value> {
        let docker = self.engine(host).await?;
        let (system, key) = (system(body)?, ssh_key(body)?);
        let size = kvm_size(body, &self.kvm_host(host, &docker).await?, None)?;
        let id = new_id()?;
        // Everything the operator can get wrong is refused here, before the job starts.
        let wanted = host_ports(&kvm_spec(&id, body, system, &size, 0)?.body);
        let port = free_port(&docker, &wanted).await?;
        let spec = kvm_spec(&id, body, system, &size, port)?;
        let name = spec.name.clone().unwrap_or_default();
        let (me, h, jid, body) = (self.clone(), host.to_string(), id.clone(), body.clone());
        let title = name.clone();
        self.start_job(
            host,
            id.clone(),
            None,
            id,
            "kvm",
            &title,
            "create",
            move |step| async move {
                let made = async {
                    // First: building the runtime takes minutes.
                    own_cache(&docker).await?;
                    ensure_runtime(&docker, &me.build, &step).await?;
                    step.set("创建机器");
                    // The container first: from here on a panel restart leaves something the list shows.
                    let mut cid = create_named(&docker, &spec, &step).await?;
                    let env = prepare_env(system, &jid, &name, &key, &size);
                    let helper = helper_body(&spec.image, &jid, "prepare", env);
                    disk_job(&docker, &helper, &step).await?;
                    let (mut port, mut taken) = (port, wanted);
                    while let Err(e) = first_start(&docker, &cid, &step).await {
                        // Something outside Docker holds the port we picked: take the next one.
                        let ours =
                            e.code == "port_in_use" && e.message.contains(&format!(" {port} "));
                        if !ours {
                            return Err(e);
                        }
                        taken.push(port);
                        docker
                            .remove_container(&cid, true, true)
                            .await
                            .map_err(engine_err)?;
                        port = free_port(&docker, &taken).await?;
                        let spec = kvm_spec(&jid, &body, system, &size, port)?;
                        cid = create_named(&docker, &spec, &step).await?;
                    }
                    Ok::<_, ClusterError>(())
                };
                match made.await {
                    Ok(()) => Ok(()),
                    Err(e) => Err(me.undo(&h, "kvm", &jid, e).await),
                }
            },
        )
    }

    /// Shut down, change, start: QEMU takes its size when it starts, and a running guest must not
    /// have its memory limit pulled from under it.
    pub(super) async fn resize_kvm(
        self: &Arc<Self>,
        host: &str,
        docker: HostEngine,
        doc: &Value,
        body: &Value,
    ) -> ClusterResult<Value> {
        complete(doc)?;
        let room = self.kvm_host(host, &docker).await?;
        let now = check_kvm_current(&docker, doc, body).await?;
        let size = kvm_size(body, &room, Some(now))?;
        let id = label(doc, LABEL_ID).unwrap_or("").to_string();
        let (me, seen) = (self.clone(), body.clone());
        self.machine_job(host, doc, "resize", move |cid, step| async move {
            step.set("正在核对大小");
            // Another job may have changed the machine since the reads above. From here on none can
            // start: what this one goes by is read now, before the guest is shut down.
            let doc = me.machine(&docker, &cid).await?;
            check_kvm_current(&docker, &doc, &seen).await?;
            let was_up = doc.pointer("/State/Running").and_then(Value::as_bool) == Some(true);
            if was_up {
                step.set("正在关机");
                stop(&docker, &cid, &step).await?;
            }
            let change = async {
                if size.disk_gb > now {
                    step.set("正在扩大磁盘");
                    let env = vec![format!("DISK_GB={}", size.disk_gb)];
                    // The machine's own image: the current one may never have been built here.
                    let image = doc.pointer("/Config/Image").and_then(Value::as_str);
                    let helper = helper_body(image.unwrap_or(""), &id, "grow", env);
                    disk_job(&docker, &helper, &step).await?;
                }
                step.set("正在改大小");
                update_limits(&docker, &cid, kvm_limits(&size), &step).await
            };
            let changed = change.await;
            if let Err(e) = &changed
                && e.is(UNCLEAR)
            {
                // The disk may be half changed: whether to boot from it is the operator's call.
                return Err(ClusterError::new(
                    e.status,
                    &e.code,
                    format!(
                        "扩大磁盘没有明确结果：{}。没有自动开机，可以再改一次大小，或者自己开机",
                        e.message
                    ),
                ));
            }
            if was_up {
                // Also after a failed change: the machine was running.
                step.set("正在开机");
                start(&docker, &cid).await?;
            }
            changed
        })
    }

    pub(super) async fn remove_kvm(
        self: &Arc<Self>,
        host: &str,
        docker: HostEngine,
        doc: &Value,
    ) -> ClusterResult<Value> {
        let id = label(doc, LABEL_ID).unwrap_or("").to_string();
        let disk = doc
            .get("Mounts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|m| m.get("Destination").and_then(Value::as_str) == Some(DISK_DIR))
            .and_then(|m| m.get("Name")?.as_str())
            .map(str::to_string);
        if let Some(name) = &disk {
            own_volume(&docker, name, &id).await?;
        }
        self.machine_job(host, doc, "delete", move |cid, step| async move {
            step.set("正在删除");
            docker
                .remove_container(&cid, true, true)
                .await
                .map_err(engine_err)?;
            // A helper of an interrupted create still holds the disk.
            sweep(&docker, &id).await?;
            match disk {
                Some(name) => remove_disk(&docker, &name, &id).await,
                None => Ok(()),
            }
        })
    }

    /// Deletes a disk that has no container any more.
    pub(super) async fn remove_stray(
        self: &Arc<Self>,
        host: &str,
        docker: HostEngine,
        name: &str,
    ) -> ClusterResult<Value> {
        let id = name.trim_start_matches(VOLUME_PREFIX).to_string();
        let doc = own_volume(&docker, name, &id)
            .await?
            .ok_or_else(not_found)?;
        no_machine(&docker, &id).await?;
        let title = label(&doc, LABEL_NAME).unwrap_or(name);
        let row = json!({ "Id": name, "Name": title, "Labels": doc.get("Labels") });
        self.machine_job(host, &row, "delete", move |name, step| async move {
            step.set("正在删除");
            // From here on no other job of this machine can start: what is there now stays.
            for helper in no_machine(&docker, &id).await? {
                docker
                    .remove_container(&helper, true, true)
                    .await
                    .map_err(engine_err)?;
            }
            // Without force: Docker refuses while any container still has it.
            remove_disk(&docker, &name, &id).await
        })
    }
}

/// The helpers left on the disk of machine `id`. Refused while the machine itself is there: the page
/// that called its disk a leftover is outdated.
async fn no_machine(docker: &HostEngine, id: &str) -> ClusterResult<Vec<String>> {
    let rows = containers_with(docker, &format!("{LABEL_ID}={id}")).await?;
    let helper = |r: &Value| label(r, LABEL_KIND) == Some(HELPER) && label(r, LABEL_ID) == Some(id);
    if !rows.iter().all(helper) {
        return Err(ClusterError::new(
            409,
            "machine_exists",
            "这块磁盘的机器还在，没有删除任何东西，请刷新后再看",
        ));
    }
    rows.iter()
        .map(|r| full_id(r).map(str::to_string))
        .collect()
}

/// [`check_current`] for a KVM machine → its disk in GB.
async fn check_kvm_current(docker: &HostEngine, doc: &Value, body: &Value) -> ClusterResult<f64> {
    let disk = disk_gb(docker, full_id(doc)?).await.ok_or_else(|| {
        ClusterError::new(502, "docker_api_error", "读不到这台机器现在的磁盘大小")
    })?;
    let (cpus, memory) = size_of(doc, true);
    check_current(
        body,
        &[("cpus", cpus), ("memory", memory), ("disk_gb", Some(disk))],
    )?;
    Ok(disk)
}

/// A machine whose create was cut short has no usable disk.
pub(super) fn complete(doc: &Value) -> ClusterResult<()> {
    if doc.pointer("/State/Status").and_then(Value::as_str) == Some("created") {
        return Err(ClusterError::new(
            409,
            "machine_incomplete",
            "这台机器没建完，不能开机，请删掉重建",
        ));
    }
    Ok(())
}

pub(super) async fn start(docker: &HostEngine, id: &str) -> ClusterResult<()> {
    docker
        .container_action(id, "start", None)
        .await
        .map_err(start_error)
}

/// Asks the guest to shut down; it is cut off only after [`STOP_SECONDS`], and the operator is told.
pub(super) async fn stop(docker: &HostEngine, id: &str, step: &Step) -> ClusterResult<()> {
    docker
        .container_action(id, "stop", Some(STOP_SECONDS))
        .await
        .map_err(engine_err)?;
    let doc = docker.inspect_container(id).await.ok().flatten();
    let code = doc
        .as_ref()
        .map(to_serde)
        .and_then(|d| d.pointer("/State/ExitCode")?.as_i64());
    match code {
        Some(CUT_OFF) => {
            step.notice("虚拟机没有正常关机，已强制断电，没写入磁盘的数据可能丢失。");
        }
        Some(_) => {}
        None => step.notice("虚拟机已经关机，但没能确认是不是正常关机。"),
    }
    Ok(())
}
