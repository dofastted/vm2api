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
pub const EGRESS_INSPECT_FORMAT: &str = "{{.State.Running}}|{{.State.Restarting}}|{{.State.Pid}}|{{index .Config.Labels \"kin.egress.cfg\"}}|{{index .Config.Labels \"kin.egress.bin\"}}|{{index .Config.Labels \"kin.egress.reload\"}}";
const PORT_SLOTS: u32 = 6000;

pub fn egress_artifact_id(proxy_id: &str) -> &str {
    if is_local_egress_id(proxy_id) {
        LOCAL_EGRESS_ID
    } else {
        proxy_id
    }
}

pub fn native_docker_platform(arch: &str) -> String {
    match arch {
        "x64" | "x86_64" => "linux/amd64".into(),
        "arm64" | "aarch64" => "linux/arm64".into(),
        _ => String::new(),
    }
}

/// Fields a running helper cannot apply via SIGHUP (changes require restart).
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

pub fn egress_bin_fingerprint(bin: &Path) -> String {
    match std::fs::read(bin) {
        Ok(bytes) => egress_fingerprint(&bytes),
        Err(_) => String::new(),
    }
}

pub fn egress_fingerprint(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))[..16].to_string()
}

#[derive(Clone, Debug)]
pub struct ContainerSpecInput<'a> {
    pub proxy_id: &'a str,
    pub body: &'a str,
    pub host_dir: &'a str,
    pub host_bin_dir: &'a str,
    pub bin_name: &'a str,
    pub image: &'a str,
    pub bin_fingerprint: &'a str,
    pub platform: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EgressContainerSpec {
    pub name: String,
    pub digest: String,
    pub args: Vec<String>,
}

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

pub fn egress_container_healthy(info: Option<&EgressContainerState>) -> bool {
    info.is_some_and(|i| i.running && !i.restarting)
}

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

pub fn egress_run_dir(project_root: &str, proxy_id: &str) -> String {
    crate::naming::egress_run_dir(project_root, proxy_id)
}

fn read_cfg(project_root: &str, proxy_id: &str) -> Option<JsValue> {
    let path = jspath::join(&[&egress_run_dir(project_root, proxy_id), "egress.json"]);
    let text = std::fs::read_to_string(path).ok()?;
    jsjson::parse(&text).ok()
}

pub fn read_egress_listen_tcp(project_root: &str, proxy_id: &str) -> String {
    read_cfg(project_root, proxy_id)
        .map(|c| str_or_empty(c.get("listen_tcp")))
        .unwrap_or_default()
}

pub fn persisted_egress_ports(project_root: &str, proxy_id: &str) -> Option<PortPair> {
    let cfg = read_cfg(project_root, proxy_id)?;
    let tcp = port_from_listen_spec(cfg.get("listen_tcp"));
    let dns = port_from_listen_spec(cfg.get("listen_dns"));
    (tcp != 0 && dns != 0).then_some(PortPair { tcp, dns })
}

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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcessFacts {
    pub config_matches: bool,
    pub old_body: Option<String>,
    pub running_fp: String,
    pub legacy_exe_fp: String,
    pub stale_pids: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessAction {
    Reuse,
    Reload,
    Restart,
}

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
