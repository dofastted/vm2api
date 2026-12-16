//! `docker run` argv → Engine API `POST /containers/create` body.
//!
//! Node starts slot containers with the docker CLI (`vm-runtime.mjs`
//! `startVmRuntimeAdmitted` / `buildKvmRunArgs`, argv = [`ContainerSpec`]);
//! the Rust control plane talks to the Engine API, so the container must come
//! out exactly as the CLI would have created it — `docker inspect` of it is
//! what the rebuild decision ([`crate::recreate`]) reads back. This is the
//! docker CLI's own translation (`cli/command/container/opts.go` `parse`) for
//! the flags the slot specs use:
//!
//! * `--memory` / `--memory-swap` / `--memory-reservation`: `units.RAMInBytes`;
//!   `--cpus`: exact decimal × 10⁹ (`NanoCPUs`, "too precise" refused);
//! * `--cap-add` / `--cap-drop`: `opts.EffectiveCapAddCapDrop` (upper case,
//!   `CAP_` prefix, `ALL` kept, de-duplicated, sorted);
//! * `--security-opt seccomp=<file>`: the file's compact JSON
//!   ([`crate::spec::SecurityOpt::engine_value`]);
//! * `--tmpfs p:opts` → `HostConfig.Tmpfs`, `-v` → `Binds` (verbatim),
//!   `--mount type=bind` → `Mounts`, `--device p` → `rwm`;
//! * `--network` / `--ip` / `--mac-address` → `NetworkMode` and the
//!   network's `EndpointsConfig` (`IPAMConfig.IPv4Address`, `MacAddress`), as
//!   the CLI sends them to a daemon with API ≥ 1.44. The MAC is **also** put in
//!   the deprecated `Config.MacAddress` (DIFFERENCES.md X14): requests carry no
//!   API version, so a daemon older than 1.44 would ignore the endpoint field
//!   and give a Docker slot a random MAC; newer daemons accept the equal value
//!   (deprecation warning only) or ignore the field.

use crate::jscompat_local::json::{JsObject, JsValue};
use crate::spec::{ContainerSpec, RunArg};

/// A `docker run` value the CLI would refuse.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CreateBodyError {
    #[error("invalid size: '{0}'")]
    InvalidSize(String),
    #[error("invalid argument \"{0}\" for \"--cpus\" flag")]
    InvalidCpus(String),
    #[error("invalid argument \"{0}\" for \"--pids-limit\" flag")]
    InvalidPids(String),
    #[error("invalid argument \"{0}\" for \"--stop-timeout\" flag")]
    InvalidStopTimeout(String),
}

/// `units.RAMInBytes`: `^(\d+(\.\d+)*) ?([kKmMgGtTpP])?[iI]?[bB]?$`, binary multiples,
/// `int64(size * multiplier)`. `-1` (unlimited swap) is accepted as -1.
pub fn ram_in_bytes(s: &str) -> Option<i64> {
    if s == "-1" {
        return Some(-1);
    }
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 {
        return None;
    }
    while i < b.len() && b[i] == b'.' {
        let start = i + 1;
        let mut j = start;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j == start {
            return None;
        }
        i = j;
    }
    let num: f64 = s[..i].parse().ok()?;
    let mut rest = &s[i..];
    rest = rest.strip_prefix(' ').unwrap_or(rest);
    let mut mult: f64 = 1.0;
    if let Some(c) = rest.chars().next() {
        let m = match c.to_ascii_lowercase() {
            'k' => Some(1u64 << 10),
            'm' => Some(1 << 20),
            'g' => Some(1 << 30),
            't' => Some(1 << 40),
            'p' => Some(1 << 50),
            _ => None,
        };
        if let Some(m) = m {
            mult = m as f64;
            rest = &rest[1..];
        }
    }
    rest = rest
        .strip_prefix('i')
        .or_else(|| rest.strip_prefix('I'))
        .unwrap_or(rest);
    rest = rest
        .strip_prefix('b')
        .or_else(|| rest.strip_prefix('B'))
        .unwrap_or(rest);
    if !rest.is_empty() {
        return None;
    }
    Some((num * mult) as i64)
}

/// `opts.NanoCPUs.Set`: the decimal value × 10⁹, which must be an integer.
pub fn nano_cpus(s: &str) -> Option<i64> {
    let (int, frac) = s.split_once('.').unwrap_or((s, ""));
    if int.is_empty() && frac.is_empty() {
        return None;
    }
    if !int.bytes().all(|c| c.is_ascii_digit()) || !frac.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let frac = frac.trim_end_matches('0');
    if frac.len() > 9 {
        return None;
    }
    let whole: i64 = if int.is_empty() { 0 } else { int.parse().ok()? };
    let part: i64 = if frac.is_empty() {
        0
    } else {
        format!("{frac:0<9}").parse().ok()?
    };
    whole.checked_mul(1_000_000_000)?.checked_add(part)
}

fn normalize_cap(c: &str) -> String {
    let up = c.trim().to_uppercase();
    if up == "ALL" || up.starts_with("CAP_") {
        up
    } else {
        format!("CAP_{up}")
    }
}

/// `opts.EffectiveCapAddCapDrop(add, drop)`: normalized sets, `ALL` trumps the rest of
/// its list, a capability in both lists is removed from both; sorted.
pub fn effective_caps(add: &[String], drop: &[String]) -> (Vec<String>, Vec<String>) {
    let norm = |caps: &[String]| {
        let mut out: std::collections::BTreeSet<String> =
            caps.iter().map(|c| normalize_cap(c)).collect();
        if out.contains("ALL") {
            out = std::iter::once("ALL".to_string()).collect();
        }
        out
    };
    let mut add = norm(add);
    let mut drop = norm(drop);
    let both: Vec<String> = drop.intersection(&add).cloned().collect();
    for c in both {
        add.remove(&c);
        drop.remove(&c);
    }
    (add.into_iter().collect(), drop.into_iter().collect())
}

fn strings(v: &[String]) -> JsValue {
    JsValue::Array(v.iter().cloned().map(JsValue::from).collect())
}

/// The create body for `spec` (the name goes in the `?name=` query).
pub fn create_body(spec: &ContainerSpec) -> Result<JsValue, CreateBodyError> {
    let mut hostname = None;
    let mut user = None;
    let mut workdir = None;
    let mut env: Vec<String> = Vec::new();
    let mut labels = JsObject::new();
    let mut stop_timeout = None;
    let mut binds: Vec<String> = Vec::new();
    let mut mounts: Vec<JsValue> = Vec::new();
    let mut tmpfs = JsObject::new();
    let mut network = None;
    let mut ip = None;
    let mut mac = None;
    let mut restart = None;
    let mut memory = None;
    let mut memory_swap = None;
    let mut memory_reservation = None;
    let mut pids = None;
    let mut nano = None;
    let mut group_add: Vec<String> = Vec::new();
    let mut read_only = false;
    let mut entrypoint = None;
    let mut disable_core_dumps = false;
    let mut init = false;
    let mut security: Vec<String> = Vec::new();
    let mut cap_add: Vec<String> = Vec::new();
    let mut cap_drop: Vec<String> = Vec::new();
    let mut devices: Vec<JsValue> = Vec::new();
    let mut dns: Vec<String> = Vec::new();
    let mut dns_opts: Vec<String> = Vec::new();
    let mut extra_hosts: Vec<String> = Vec::new();
    let ram = |v: &str| ram_in_bytes(v).ok_or_else(|| CreateBodyError::InvalidSize(v.into()));
    for a in &spec.args {
        match a {
            RunArg::Detach => {}
            RunArg::Name(_) => {}
            RunArg::Hostname(v) => hostname = Some(v.clone()),
            RunArg::Network(v) => network = Some(v.clone()),
            RunArg::Ip(v) => ip = Some(v.clone()),
            RunArg::Restart(v) => restart = Some(v.clone()),
            RunArg::StopTimeout(v) => stop_timeout = Some(*v),
            RunArg::Memory(v) => memory = Some(ram(v)?),
            RunArg::MemorySwap(v) => memory_swap = Some(ram(v)?),
            RunArg::MemoryReservation(v) => memory_reservation = Some(ram(v)?),
            RunArg::PidsLimit(v) => {
                pids = Some(
                    v.parse::<i64>()
                        .map_err(|_| CreateBodyError::InvalidPids(v.clone()))?,
                )
            }
            RunArg::Cpus(v) => {
                nano = Some(nano_cpus(v).ok_or_else(|| CreateBodyError::InvalidCpus(v.clone()))?)
            }
            RunArg::User(v) => user = Some(v.clone()),
            RunArg::GroupAdd(v) => group_add.push(v.clone()),
            RunArg::ReadOnly => read_only = true,
            RunArg::Entrypoint(v) => entrypoint = Some(v.clone()),
            RunArg::DisableCoreDumps => disable_core_dumps = true,
            RunArg::Tmpfs { path, opts } => tmpfs.set(path.clone(), opts.clone()),
            RunArg::SecurityOpt(o) => security.push(o.engine_value()),
            RunArg::Init => init = true,
            RunArg::CapDrop(v) => cap_drop.push(v.clone()),
            RunArg::CapAdd(v) => cap_add.push(v.clone()),
            RunArg::Device(v) => {
                let (host, inner, perms) = match v.split(':').collect::<Vec<_>>().as_slice() {
                    [h] => (h.to_string(), h.to_string(), "rwm".to_string()),
                    [h, c] if !c.is_empty() && c.chars().all(|x| "rwm".contains(x)) => {
                        (h.to_string(), h.to_string(), c.to_string())
                    }
                    [h, c] => (h.to_string(), c.to_string(), "rwm".to_string()),
                    [h, c, p, ..] => (h.to_string(), c.to_string(), p.to_string()),
                    [] => (String::new(), String::new(), "rwm".to_string()),
                };
                devices.push(JsValue::Object(
                    JsObject::new()
                        .with("PathOnHost", host)
                        .with("PathInContainer", inner)
                        .with("CgroupPermissions", perms),
                ));
            }
            RunArg::Label { key, value } => labels.set(key.clone(), value.clone()),
            RunArg::Volume {
                source,
                target,
                readonly,
            } => binds.push(format!(
                "{source}:{target}{}",
                if *readonly { ":ro" } else { "" }
            )),
            RunArg::BindMount {
                source,
                target,
                readonly,
            } => {
                let mut m = JsObject::new()
                    .with("Type", "bind")
                    .with("Source", source.clone())
                    .with("Target", target.clone());
                if *readonly {
                    m.set("ReadOnly", true);
                }
                mounts.push(JsValue::Object(m));
            }
            RunArg::MacAddress(v) => mac = Some(v.clone()),
            RunArg::Env(v) => env.push(v.clone()),
            RunArg::AddHost(v) => extra_hosts.push(v.clone()),
            RunArg::Dns(v) => dns.push(v.clone()),
            RunArg::DnsOpt(v) => dns_opts.push(v.clone()),
            RunArg::Workdir(v) => workdir = Some(v.clone()),
        }
    }

    let mut cfg = JsObject::new();
    if let Some(h) = hostname {
        cfg.set("Hostname", h);
    }
    if let Some(u) = user {
        cfg.set("User", u);
    }
    if !env.is_empty() {
        cfg.set("Env", strings(&env));
    }
    if !spec.cmd.is_empty() {
        cfg.set("Cmd", strings(&spec.cmd));
    }
    if let Some(entrypoint) = entrypoint {
        cfg.set("Entrypoint", strings(&[entrypoint]));
    }
    cfg.set("Image", spec.image.image.clone());
    if let Some(w) = workdir {
        cfg.set("WorkingDir", w);
    }
    if let Some(m) = &mac {
        cfg.set("MacAddress", m.clone());
    }
    cfg.set("Labels", labels);
    if let Some(t) = stop_timeout {
        cfg.set("StopTimeout", t);
    }

    let mut hc = JsObject::new();
    if !binds.is_empty() {
        hc.set("Binds", strings(&binds));
    }
    hc.set(
        "NetworkMode",
        network.clone().unwrap_or_else(|| "default".into()),
    );
    if let Some(r) = restart {
        let (name, max) = match r.split_once(':') {
            Some((n, m)) => (n.to_string(), m.parse::<i64>().unwrap_or(0)),
            None => (r, 0),
        };
        hc.set(
            "RestartPolicy",
            JsObject::new()
                .with("Name", name)
                .with("MaximumRetryCount", max),
        );
    }
    let (add, drop) = effective_caps(&cap_add, &cap_drop);
    if !add.is_empty() {
        hc.set("CapAdd", strings(&add));
    }
    if !drop.is_empty() {
        hc.set("CapDrop", strings(&drop));
    }
    if !dns.is_empty() {
        hc.set("Dns", strings(&dns));
    }
    if !dns_opts.is_empty() {
        hc.set("DnsOptions", strings(&dns_opts));
    }
    if !extra_hosts.is_empty() {
        hc.set("ExtraHosts", strings(&extra_hosts));
    }
    if !group_add.is_empty() {
        hc.set("GroupAdd", strings(&group_add));
    }
    if read_only {
        hc.set("ReadonlyRootfs", true);
    }
    if !security.is_empty() {
        hc.set("SecurityOpt", strings(&security));
    }
    if !tmpfs.is_empty() {
        hc.set("Tmpfs", tmpfs);
    }
    if init {
        hc.set("Init", true);
    }
    if disable_core_dumps {
        hc.set(
            "Ulimits",
            JsValue::Array(vec![JsValue::Object(
                JsObject::new()
                    .with("Name", "core")
                    .with("Soft", 0)
                    .with("Hard", 0),
            )]),
        );
    }
    if let Some(m) = memory {
        hc.set("Memory", m);
    }
    if let Some(m) = memory_reservation {
        hc.set("MemoryReservation", m);
    }
    if let Some(m) = memory_swap {
        hc.set("MemorySwap", m);
    }
    if let Some(n) = nano {
        hc.set("NanoCpus", n);
    }
    if let Some(p) = pids {
        hc.set("PidsLimit", p);
    }
    if !devices.is_empty() {
        hc.set("Devices", JsValue::Array(devices));
    }
    if !mounts.is_empty() {
        hc.set("Mounts", JsValue::Array(mounts));
    }
    cfg.set("HostConfig", hc);

    // The CLI adds an endpoint for the network only when `--ip` / `--mac-address` set one.
    let mut endpoints = JsObject::new();
    if let Some(net) = network.filter(|n| !matches!(n.as_str(), "" | "default")) {
        let mut ep = JsObject::new();
        if let Some(ip) = ip {
            ep.set("IPAMConfig", JsObject::new().with("IPv4Address", ip));
        }
        if let Some(m) = mac {
            ep.set("MacAddress", m);
        }
        if !ep.is_empty() {
            endpoints.set(net, ep);
        }
    }
    cfg.set(
        "NetworkingConfig",
        JsObject::new().with("EndpointsConfig", endpoints),
    );
    Ok(JsValue::Object(cfg))
}
