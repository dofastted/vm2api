//! The per-exit helper (kin-proxy, shipped as `kin-egress` too) — pure parts of
//! `vm/egress.mjs`: container spec and digest (:1459-1544), bin fingerprint
//! (:1565), inspect format (:1586-1607), cmdline ownership (:635-660), listen
//! port pairs (:352, :696-751) and the process-runtime reuse decision
//! (`startEgressProcess` :1854-1885).

use std::path::Path;

use sha2::{Digest as _, Sha256};

use super::EgressContainerState;
use crate::jscompat_local::json::{self as jsjson, JsValue};
use crate::jscompat_local::path as jspath;
use crate::kind::str_or_empty;
use crate::naming::{
    LOCAL_EGRESS_ID, PortPair, egress_container_name, is_local_egress_id, ports_for_proxy,
    ports_for_proxy_probing, proxy_key,
};

pub const EGRESS_NOFILE: u64 = 1_048_576;
pub const EGRESS_CONTAINER_CFG_DIR: &str = "/etc/kin-egress";
pub const EGRESS_CONTAINER_BIN_DIR: &str = "/opt/kin-egress-bin";
/// `EGRESS_INSPECT_FORMAT`.
pub const EGRESS_INSPECT_FORMAT: &str = "{{.State.Running}}|{{.State.Restarting}}|{{.State.Pid}}|{{index .Config.Labels \"kin.egress.cfg\"}}|{{index .Config.Labels \"kin.egress.bin\"}}|{{index .Config.Labels \"kin.egress.reload\"}}";
const PORT_SLOTS: u32 = 6000;

/// `egressArtifactId(proxyId)`: every local row shares the `px-local` artifacts.
pub fn egress_artifact_id(proxy_id: &str) -> &str {
    if is_local_egress_id(proxy_id) {
        LOCAL_EGRESS_ID
    } else {
        proxy_id
    }
}

/// `nativeDockerPlatform(arch)` (`process.arch` names).
pub fn native_docker_platform(arch: &str) -> String {
    match arch {
        "x64" | "x86_64" => "linux/amd64".into(),
        "arm64" | "aarch64" => "linux/arm64".into(),
        _ => String::new(),
    }
}

/// `egressRebuildKey(body)`: fields a running helper cannot take by SIGHUP.
pub fn egress_rebuild_key(body: &str) -> String {
    match jsjson::parse(body) {
        Ok(cfg) => [
            str_or_empty(cfg.get("proxy_id")),
            str_or_empty(cfg.get("listen_tcp")),
            str_or_empty(cfg.get("listen_dns")),
        ]
        .join("\0"),
        Err(_) => body.to_string(),
    }
}

/// `egressBinFingerprint(bin)`: first 16 hex of sha256(file bytes), `""` when unreadable.
pub fn egress_bin_fingerprint(bin: &Path) -> String {
    match std::fs::read(bin) {
        Ok(bytes) => egress_fingerprint(&bytes),
        Err(_) => String::new(),
    }
}

/// The form `egress.binfp` and the `kin.egress.bin` label use: first 16 hex of sha256.
pub fn egress_fingerprint(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))[..16].to_string()
}

/// Inputs of `egressContainerSpec`.
#[derive(Clone, Debug)]
pub struct ContainerSpecInput<'a> {
    pub proxy_id: &'a str,
    pub body: &'a str,
    pub host_dir: &'a str,
    pub host_bin_dir: &'a str,
    pub bin_name: &'a str,
    pub image: &'a str,
    pub bin_fingerprint: &'a str,
    /// `nativeDockerPlatform()`; `""` = no `--platform`.
    pub platform: &'a str,
}

/// `{ name, digest, args }` of one helper container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EgressContainerSpec {
    pub name: String,
    pub digest: String,
    /// `docker run …` argv without `docker`.
    pub args: Vec<String>,
}

/// `egressContainerSpec(...)`.
pub fn egress_container_spec(i: &ContainerSpecInput<'_>) -> EgressContainerSpec {
    let name = egress_container_name(i.proxy_id);
    let material = [
        "egress-v2",
        &egress_rebuild_key(i.body),
        i.host_dir,
        i.host_bin_dir,
        i.bin_name,
        i.bin_fingerprint,
    ]
    .join("\0");
    let digest = hex::encode(Sha256::digest(material.as_bytes()))[..16].to_string();
    let mut args: Vec<String> = [
        "run",
        "-d",
        "--name",
        &name,
        "--network",
        "host",
        "--restart",
        "unless-stopped",
        "--read-only",
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "--user",
        "0:0",
        "--log-driver",
        "local",
        "--log-opt",
        "max-size=10m",
        "--ulimit",
        &format!("nofile={EGRESS_NOFILE}:{EGRESS_NOFILE}"),
        "--label",
        "kin.egress=1",
        "--label",
        "kin.egress.local=1",
        "--label",
        &format!("kin.egress.proxy={}", i.proxy_id),
        "--label",
        &format!("kin.egress.cfg={digest}"),
        "--label",
        &format!("kin.egress.bin={}", i.bin_fingerprint),
        "--label",
        "kin.egress.reload=hup",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();
    if !i.platform.is_empty() {
        args.push("--platform".into());
        args.push(i.platform.to_string());
    }
    for a in [
        "-v".to_string(),
        format!("{}:{EGRESS_CONTAINER_CFG_DIR}:ro", i.host_dir),
        "-v".to_string(),
        format!("{}:{EGRESS_CONTAINER_BIN_DIR}:ro", i.host_bin_dir),
        "--entrypoint".to_string(),
        format!("{EGRESS_CONTAINER_BIN_DIR}/{}", i.bin_name),
        i.image.to_string(),
        "-config".to_string(),
        format!("{EGRESS_CONTAINER_CFG_DIR}/egress.json"),
    ] {
        args.push(a);
    }
    EgressContainerSpec { name, digest, args }
}

/// `parseEgressInspect(name, r)` on CLI output (`None` = no such container).
pub fn parse_egress_inspect(
    ok: bool,
    stdout: &str,
    stderr: &str,
) -> Result<Option<EgressContainerState>, String> {
    if !ok {
        let e = stderr.to_lowercase();
        if e.contains("no such object") || e.contains("no such container") {
            return Ok(None);
        }
        return Err("egress_container_inspect_unavailable".into());
    }
    let f: Vec<&str> = stdout.trim().split('|').collect();
    let g = |i: usize| f.get(i).copied().unwrap_or("");
    Ok(Some(EgressContainerState {
        running: g(0) == "true",
        restarting: g(1) == "true",
        pid: g(2).trim().parse().unwrap_or(0),
        digest: g(3).trim().to_string(),
        bin: g(4).trim().to_string(),
        reload: g(5).trim().to_string(),
    }))
}

/// `egressContainerHealthy(info)`: running and not in a restart loop.
pub fn egress_container_healthy(info: Option<&EgressContainerState>) -> bool {
    info.is_some_and(|i| i.running && !i.restarting)
}

/// `egressCmdlineMatches(cmdline, configPath)`: a kin-proxy / kin-egress started
/// with `-config <this run dir>/egress.json`.
pub fn egress_cmdline_matches(cmdline: &str, config_path: &str) -> bool {
    let args: Vec<&str> = cmdline.split('\0').filter(|a| !a.is_empty()).collect();
    let Some(ci) = args.iter().position(|a| *a == "-config") else {
        return false;
    };
    let Some(argument) = args.get(ci + 1).filter(|a| !a.is_empty()) else {
        return false;
    };
    let command = args.iter().any(|a| {
        let base = jspath::basename(a);
        base.starts_with("kin-egress") || base.starts_with("kin-proxy")
    });
    command
        && jspath::basename(argument) == jspath::basename(config_path)
        && argument.contains(&jspath::basename(&jspath::dirname(config_path)))
}

/// `portFromListenSpec(spec)`: trailing `:port` (1–65535) or 0.
pub fn port_from_listen_spec(spec: Option<&JsValue>) -> u32 {
    let s = str_or_empty(spec);
    let last = jsjson::js_trim(&s)
        .rsplit(':')
        .next()
        .unwrap_or("")
        .to_string();
    let n = crate::proxy_pool::js_number(Some(&JsValue::from(last)));
    if n.is_finite() && n.fract() == 0.0 && n > 0.0 && n < 65536.0 {
        n as u32
    } else {
        0
    }
}

/// `egressRunDir(projectRoot, proxyId)`.
pub fn egress_run_dir(project_root: &str, proxy_id: &str) -> String {
    crate::naming::egress_run_dir(project_root, proxy_id)
}

fn read_cfg(project_root: &str, proxy_id: &str) -> Option<JsValue> {
    let path = jspath::join(&[&egress_run_dir(project_root, proxy_id), "egress.json"]);
    let text = std::fs::read_to_string(path).ok()?;
    jsjson::parse(&text).ok()
}

/// `readEgressListenTcp(projectRoot, proxyId)`.
pub fn read_egress_listen_tcp(project_root: &str, proxy_id: &str) -> String {
    read_cfg(project_root, proxy_id)
        .map(|c| str_or_empty(c.get("listen_tcp")))
        .unwrap_or_default()
}

/// `persistedEgressPorts(projectRoot, proxyId)`: the pair a helper was started with.
pub fn persisted_egress_ports(project_root: &str, proxy_id: &str) -> Option<PortPair> {
    let cfg = read_cfg(project_root, proxy_id)?;
    let tcp = port_from_listen_spec(cfg.get("listen_tcp"));
    let dns = port_from_listen_spec(cfg.get("listen_dns"));
    (tcp != 0 && dns != 0).then_some(PortPair { tcp, dns })
}

/// `allocatedEgressPorts(projectRoot, exceptProxyId)`: ports other helpers hold.
pub fn allocated_egress_ports(
    project_root: &str,
    except_proxy_id: &str,
) -> std::collections::BTreeSet<u32> {
    let mut used = std::collections::BTreeSet::new();
    let base = jspath::join(&[project_root, "data", "run", "egress"]);
    let except = proxy_key(egress_artifact_id(except_proxy_id));
    let Ok(entries) = std::fs::read_dir(&base) else {
        return used;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name == except {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(entry.path().join("egress.json")) else {
            continue;
        };
        let Ok(cfg) = jsjson::parse(&text) else {
            continue;
        };
        for k in ["listen_tcp", "listen_dns"] {
            let p = port_from_listen_spec(cfg.get(k));
            if p != 0 {
                used.insert(p);
            }
        }
    }
    used
}

/// `resolveEgressPorts(projectRoot, proxyId)`: keep the started pair, else probe
/// past the pairs other helpers hold. `Err` = `egress_ports_exhausted`.
pub fn resolve_egress_ports(project_root: &str, proxy_id: &str) -> Result<PortPair, String> {
    if let Some(p) = persisted_egress_ports(project_root, proxy_id) {
        return Ok(p);
    }
    let used = allocated_egress_ports(project_root, proxy_id);
    if used.is_empty() {
        return Ok(ports_for_proxy(proxy_id));
    }
    ports_for_proxy_probing(
        proxy_id,
        |pair| used.contains(&pair.tcp) || used.contains(&pair.dns),
        PORT_SLOTS,
    )
    .ok_or_else(|| "egress_ports_exhausted: no free pair in 6000 slots from 20000".to_string())
}

/// Facts about a running process-runtime helper, as `startEgressProcess` gathers them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcessFacts {
    /// The pid file's process is alive, runs a non-deleted binary and its cmdline owns this config.
    pub config_matches: bool,
    /// Body of the `egress.json` on disk (`None` = unreadable / not JSON).
    pub old_body: Option<String>,
    /// `egress.binfp` (fingerprint the running helper was started from), `""` when absent.
    pub running_fp: String,
    /// Fingerprint of `/proc/<pid>/exe` when `running_fp` is empty (legacy helpers), `""` otherwise.
    pub legacy_exe_fp: String,
    /// Other live processes owning this config.
    pub stale_pids: usize,
}

/// What to do with the helper of one exit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessAction {
    /// Same binary, same config, nobody else on it: leave it alone.
    Reuse,
    /// Same listeners and a reload-capable binary: rewrite config + SIGHUP.
    Reload,
    /// Anything else: stop the owners and spawn anew.
    Restart,
}

/// The reuse decision of `startEgressProcess` (process runtime).
pub fn process_action(
    facts: &ProcessFacts,
    wanted_body: &str,
    bin_fp: &str,
    listen_tcp: &str,
    listen_dns: &str,
) -> ProcessAction {
    if !facts.config_matches {
        return ProcessAction::Restart;
    }
    let Some(old_text) = &facts.old_body else {
        return ProcessAction::Restart;
    };
    let Ok(old) = jsjson::parse(old_text) else {
        return ProcessAction::Restart;
    };
    let fp_matches = !bin_fp.is_empty() && facts.running_fp == bin_fp;
    let legacy = facts.running_fp.is_empty()
        && !bin_fp.is_empty()
        && !facts.legacy_exe_fp.is_empty()
        && facts.legacy_exe_fp == bin_fp;
    let same_binary = fp_matches || legacy;
    let no_stale = facts.stale_pids == 0;
    let old_body = old
        .as_object()
        .map(super::config::egress_config_body)
        .unwrap_or_else(|| format!("{}\n", jsjson::stringify_pretty(&old)));
    if same_binary && old_body == wanted_body && no_stale {
        return ProcessAction::Reuse;
    }
    if fp_matches
        && old.get("listen_tcp") == Some(&JsValue::from(listen_tcp))
        && old.get("listen_dns") == Some(&JsValue::from(listen_dns))
        && no_stale
    {
        return ProcessAction::Reload;
    }
    ProcessAction::Restart
}
