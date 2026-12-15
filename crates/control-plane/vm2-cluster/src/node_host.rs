//! Node facts read over the link: the SSH user (`node-edit.mjs:88 readNodeHost`) and the host
//! stats line set of the health check (`node-host.mjs`).

use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::error::{ClusterError, ClusterResult};
use crate::ssh::session::{SshSession, exec_collect, shell_quote};

pub const NODE_HOST_TIMEOUT_MS: u64 = 5_000;

/// `{ uid, gid, home, root, sudo, platform }`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeHost {
    pub uid: u32,
    pub gid: u32,
    pub home: String,
    /// `$HOME/.vm2api` — where slot trees live.
    pub root: String,
    pub sudo: bool,
    pub platform: String,
}

impl NodeHost {
    pub fn to_json(&self) -> Value {
        json!({"uid": self.uid, "gid": self.gid, "home": self.home, "root": self.root, "sudo": self.sudo, "platform": self.platform})
    }
}

pub const READ_NODE_HOST_SCRIPT: &str = "id -u; id -g; printf \"%s\\n\" \"$HOME\"; if sudo -n true 2>/dev/null; then echo sudo; else echo nosudo; fi; uname -s";

/// `nodePlatformOf(kernel)`.
pub fn node_platform_of(kernel: &str) -> &'static str {
    if kernel.trim() == "Darwin" {
        "darwin"
    } else {
        "linux"
    }
}

/// Parse the output of [`READ_NODE_HOST_SCRIPT`] (`code` = exit status).
pub fn parse_node_host(code: Option<i64>, stdout: &str) -> ClusterResult<NodeHost> {
    let mut lines = stdout.split('\n').map(crate::ssh::text::js_trim);
    let uid = lines.next().unwrap_or("");
    let gid = lines.next().unwrap_or("");
    let home = lines.next().unwrap_or("");
    let sudo = lines.next().unwrap_or("");
    let kernel = lines.next().unwrap_or("");
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if code != Some(0) || !digits(uid) || !digits(gid) || !home.starts_with('/') {
        return Err(ClusterError::new(
            502,
            "remote_host_unknown",
            "读取节点用户信息失败",
        ));
    }
    Ok(NodeHost {
        uid: uid.parse().unwrap_or(u32::MAX),
        gid: gid.parse().unwrap_or(u32::MAX),
        home: home.to_string(),
        root: format!("{}/.vm2api", home.trim_end_matches('/')),
        sudo: sudo == "sudo",
        platform: node_platform_of(kernel).to_string(),
    })
}

/// `readNodeHost(client)`.
pub async fn read_node_host(s: &dyn SshSession) -> ClusterResult<NodeHost> {
    let r = exec_collect(
        s,
        &format!("sh -c {}", shell_quote(READ_NODE_HOST_SCRIPT)),
        Duration::from_millis(15_000),
        1 << 20,
    )
    .await?;
    parse_node_host(r.code, &r.stdout)
}

fn disk_line(target: &str) -> String {
    format!("df -Pk {target} 2>/dev/null | awk 'NR==2{{print \"disk\", $2, $3, $4}}'")
}

const DISK_MOUNTS_LINUX: &str = "df -Pkl -x tmpfs -x devtmpfs -x overlay -x squashfs -x efivarfs -x cgroup2   -x proc -x sysfs -x devpts -x securityfs -x pstore -x bpf -x tracefs   -x hugetlbfs -x mqueue -x debugfs -x configfs -x fusectl -x nsfs 2>/dev/null   | awk 'NR>1 && index($1,\"/dev/\")==1 {print \"diskmnt\", $1, $6, $2, $3, $4}'";

/// `NODE_HOST_COMMAND` (Linux; macOS nodes are not supported by the Rust control plane).
pub fn node_host_command() -> String {
    let script = [
        "grep \"^cpu \" /proc/stat | sed \"s/^cpu /cpustat0 /\" 2>/dev/null || true".to_string(),
        "echo \"ncpu $(nproc)\"".into(),
        "echo \"load $(cat /proc/loadavg)\"".into(),
        "grep -E '^(MemTotal|MemAvailable):' /proc/meminfo".into(),
        disk_line("/"),
        DISK_MOUNTS_LINUX.into(),
        "for d in /sys/fs/cgroup/system.slice/docker-*.scope /sys/fs/cgroup/docker/*; do".into(),
        "  [ -r \"$d/memory.current\" ] || continue".into(),
        "  echo \"cg $(cat \"$d/memory.current\") $(awk '$1==\"inactive_file\"{print $2}' \"$d/memory.stat\" 2>/dev/null)\"".into(),
        "done".into(),
        "sleep 0.2".into(),
        "grep \"^cpu \" /proc/stat | sed \"s/^cpu /cpustat1 /\" 2>/dev/null || true".into(),
    ]
    .join("\n");
    format!("sh -c {}", shell_quote(&script))
}

fn num(s: Option<&str>) -> Option<f64> {
    let s = s?;
    // JS Number(''): 0; Number('x'): NaN.
    let t = s.trim();
    let v = if t.is_empty() {
        0.0
    } else {
        t.parse::<f64>().ok()?
    };
    v.is_finite().then_some(v)
}

/// `diskFigures(total, used, avail)`.
pub fn disk_figures(
    total: Option<f64>,
    used: Option<f64>,
    avail: Option<f64>,
) -> (Value, Value, Value) {
    match (total, used, avail) {
        (Some(t), Some(u), Some(a)) if t > 0.0 && u >= 0.0 && a >= 0.0 && u + a > 0.0 => (
            json!(t as i64),
            json!(u as i64),
            num_json(round1_div(u, u + a)),
        ),
        _ => (Value::Null, Value::Null, Value::Null),
    }
}

fn round1_div(a: f64, b: f64) -> f64 {
    crate::ssh::backoff::js_round(a / b * 1000.0) / 10.0
}

/// A JS number as JSON (integers without `.0`).
pub fn num_json(x: f64) -> Value {
    if x.fract() == 0.0 && x.abs() < 9.0e15 {
        json!(x as i64)
    } else {
        json!(x)
    }
}

fn parse_cpu_line(line: &str) -> Option<(f64, f64)> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    let nums: Vec<f64> = parts
        .iter()
        .skip(1)
        .take(8)
        .filter_map(|p| num(Some(p)))
        .filter(|v| *v >= 0.0)
        .collect();
    if nums.len() < 4 {
        return None;
    }
    let idle = nums[3] + nums.get(4).copied().unwrap_or(0.0);
    let total: f64 = nums.iter().sum();
    (total > 0.0).then_some((idle, total))
}

/// `parseNodeHost(stdout)`: the health host block, `None` when the essentials are missing.
pub fn parse_node_stats(stdout: &str) -> Option<Value> {
    let mut cpu_count = None;
    let mut load: Vec<Option<f64>> = Vec::new();
    let mut mem_total = None;
    let mut mem_available = None;
    let mut containers_mem: Option<f64> = None;
    let mut s0 = None;
    let mut s1 = None;
    let mut disk = (Value::Null, Value::Null, Value::Null);
    let mut disks = Vec::new();
    let kib = |v: Option<&&str>| num(v.copied()).map(|k| k * 1024.0);
    for line in stdout.split('\n') {
        let parts: Vec<&str> = line.split_whitespace().collect();
        match parts.first().copied() {
            Some("ncpu") => cpu_count = num(parts.get(1).copied()),
            Some("load") => {
                load = (1..4.min(parts.len()))
                    .map(|i| num(parts.get(i).copied()))
                    .collect()
            }
            Some("cpustat0") => s0 = parse_cpu_line(line),
            Some("cpustat1") => s1 = parse_cpu_line(line),
            Some("MemTotal:") => mem_total = num(parts.get(1).copied()).map(|v| v * 1024.0),
            Some("MemAvailable:") => mem_available = num(parts.get(1).copied()).map(|v| v * 1024.0),
            Some("disk") => {
                disk = disk_figures(kib(parts.get(1)), kib(parts.get(2)), kib(parts.get(3)))
            }
            Some("diskmnt") => {
                let device = parts.get(1).copied().unwrap_or("");
                let mount = parts.get(2).copied().unwrap_or("");
                let (t, u, p) =
                    disk_figures(kib(parts.get(3)), kib(parts.get(4)), kib(parts.get(5)));
                if device.starts_with("/dev/")
                    && mount.starts_with('/')
                    && mount != "/boot"
                    && mount != "/boot/efi"
                    && !t.is_null()
                {
                    disks.push(
                        json!({"device": device, "mount": mount, "total": t, "used": u, "pct": p}),
                    );
                }
            }
            Some("cg") => {
                if let Some(cur) = num(parts.get(1).copied()) {
                    let inactive = num(parts.get(2).copied()).unwrap_or(0.0);
                    containers_mem =
                        Some(containers_mem.unwrap_or(0.0) + (cur - inactive).max(0.0));
                }
            }
            _ => {}
        }
    }
    let cpu_count = cpu_count.filter(|c| *c != 0.0)?;
    let load1 = load.first().copied().flatten()?;
    let mem_total = mem_total.filter(|m| *m != 0.0)?;
    let mem_available = mem_available?;
    let mem_used = (mem_total - mem_available).max(0.0);
    let cpu_pct = match (s0, s1) {
        (Some((i0, t0)), Some((i1, t1))) if t1 - t0 > 0.0 => {
            let td = t1 - t0;
            let busy = (td - (i1 - i0).max(0.0)).max(0.0);
            crate::ssh::backoff::js_round((busy / td * 1000.0).clamp(0.0, 1000.0)) / 10.0
        }
        _ => crate::ssh::backoff::js_round((load1 / cpu_count * 1000.0).min(1000.0)) / 10.0,
    };
    let mut m = Map::new();
    m.insert("cpu_count".into(), num_json(cpu_count));
    m.insert("load1".into(), num_json(load1));
    // `[load1, load5, load15] = load`: a missing field is `undefined` (dropped by JSON), a
    // non-numeric one is `null`.
    if let Some(v) = load.get(1) {
        m.insert("load5".into(), v.map_or(Value::Null, num_json));
    }
    if let Some(v) = load.get(2) {
        m.insert("load15".into(), v.map_or(Value::Null, num_json));
    }
    m.insert("cpu_pct".into(), num_json(cpu_pct));
    m.insert("mem_total".into(), num_json(mem_total));
    m.insert("mem_used".into(), num_json(mem_used));
    m.insert("mem_pct".into(), num_json(round1_div(mem_used, mem_total)));
    m.insert(
        "containers_mem".into(),
        containers_mem.map_or(Value::Null, num_json),
    );
    m.insert("disk_total".into(), disk.0);
    m.insert("disk_used".into(), disk.1);
    m.insert("disk_pct".into(), disk.2);
    if !disks.is_empty() {
        m.insert("disks".into(), Value::Array(disks));
    }
    Some(Value::Object(m))
}
