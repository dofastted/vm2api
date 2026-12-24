//! The slot exit as the start path sees it (Node `vm-runtime.mjs:2026-2031`).
//!
//! With the exit executor attached ([`EgressHost::exec`], I2b: vm2-hostports `egress`), the start
//! path runs Node's `ensureProxyEgress(projectRoot, vm.proxy)` for the exit **recorded on the
//! slot** — network, iptables chain and kin-egress helper of that one exit — and boots on its
//! network. Nothing here picks, changes or rebinds an exit, or touches another exit's plumbing.
//! Without an executor it only *checks*: the exit must be usable and its network must exist, else
//! Node's refusal text.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Once};
use vm2_core::EnvMap;
use vm2_slot::docker_engine::{Engine, UnixConnector};
use vm2_slot::json_bridge::from_serde;

/// `resolveEgressBin({ projectRoot, cluster })` (egress.mjs:91): explicit env first, then the
/// first existing `kin-proxy` (`cluster-bin-amd64/`, `<project>/bin`, `/opt/vm2api/bin`,
/// `/opt/kin-gateway/bin`). Returns (bin, is_go).
///
/// `is_go` is always false: `KIN_EGRESS_ENGINE=go` no longer selects anything, and a custom Go
/// program is given the Rust config too (it ignores the fields it does not know). The value and
/// the branches that read it go away with the Go program.
///
/// A panel upgrade never rewrites compose files or `.env`, and they may still pin
/// `KIN_EGRESS_BIN` / `KIN_CLUSTER_EGRESS_BIN` to a default `kin-egress`: such a value counts
/// as unset.
pub fn resolve_egress_bin(env: &EnvMap, project_root: &Path, cluster: bool) -> (PathBuf, bool) {
    let get = |k: &str| env.get(k).map(str::trim).filter(|v| !v.is_empty());
    if get("KIN_EGRESS_ENGINE") == Some("go") {
        static RETIRED: Once = Once::new();
        RETIRED.call_once(|| {
            tracing::warn!(
                "[egress] KIN_EGRESS_ENGINE=go no longer has any effect; exit helpers run kin-proxy"
            );
        });
    }
    let default_bin_dirs = [
        project_root.join("bin"),
        PathBuf::from(concat!("/opt", "/vm2api/bin")),
        PathBuf::from(concat!("/opt", "/kin-gateway/bin")),
    ];
    let cluster_bin_dirs = [
        project_root.join("cluster-bin-amd64"),
        PathBuf::from(concat!("/opt", "/vm2api/cluster-bin-amd64")),
    ];
    let old_default = |b: &str| {
        default_bin_dirs
            .iter()
            .chain(&cluster_bin_dirs)
            .any(|dir| Path::new(b) == dir.join("kin-egress"))
    };
    let custom = |key: &str| {
        let b = get(key)?;
        if !old_default(b) {
            return Some(PathBuf::from(b));
        }
        static IGNORED: Once = Once::new();
        IGNORED.call_once(|| {
            tracing::warn!(
                key,
                path = b,
                "[egress] the path is an old default kin-egress; using kin-proxy"
            );
        });
        None
    };
    if cluster && let Some(bin) = custom("KIN_CLUSTER_EGRESS_BIN") {
        return (bin, false);
    }
    if let Some(bin) = custom("KIN_EGRESS_BIN") {
        return (bin, false);
    }
    let mut candidates = Vec::new();
    if cluster {
        candidates.push(project_root.join("cluster-bin-amd64/kin-proxy"));
    }
    candidates.extend(default_bin_dirs.iter().map(|dir| dir.join("kin-proxy")));
    let bin = candidates
        .iter()
        .find(|p| p.exists())
        .cloned()
        .unwrap_or_else(|| candidates[0].clone());
    (bin, false)
}

/// The start path's exit (see module docs).
pub struct EgressHost {
    pub engine: Arc<Engine<UnixConnector>>,
    /// The exit executor; `None` = check only.
    pub exec: Option<Arc<dyn vm2_hostports::egress::VmEgress>>,
    /// `settings.proxy_pool_config` as the pool currently holds it.
    pub pool_config: Option<PoolConfigFn>,
}

/// Reads the pool's `proxy_pool_config`.
pub type PoolConfigFn = Arc<
    dyn Fn() -> vm2_hostports::BoxFut<'static, Option<vm2_slot::jscompat_local::json::JsObject>>
        + Send
        + Sync,
>;

impl EgressHost {
    /// Check-only (no executor).
    pub fn check_only(engine: Arc<Engine<UnixConnector>>) -> Self {
        Self {
            engine,
            exec: None,
            pool_config: None,
        }
    }

    /// The start path (`startVmRuntimeAdmitted` :2026, BOOT-A11 closed): `{ ok: true, network }`
    /// once the slot's bound exit is up on its network; otherwise Node's refusal
    /// (`ipv6_disabled` / `egress network missing; refusing host fallback` / the executor's
    /// error). Without an executor: [`Self::check_for_vm`].
    pub async fn ensure_for_vm(&self, vm: &Value) -> Value {
        if let Some(exec) = &self.exec {
            let cfg = match &self.pool_config {
                Some(f) => f().await,
                None => None,
            };
            return exec.ensure_for_vm(vm, cfg.as_ref()).await;
        }
        self.check_for_vm(vm).await
    }

    /// Check only: the exit is usable and its network exists (never builds anything). The
    /// reload path uses this — Node's `reloadSlotWorker` never runs the exit executor.
    pub async fn check_for_vm(&self, vm: &Value) -> Value {
        let js = from_serde(vm);
        if let Some(reason) = vm2_slot::socks::proxy_blocked_reason(js.get("proxy"), false) {
            return json!({ "ok": false, "status": 409, "code": "proxy_unavailable", "error": reason });
        }
        let network = vm2_slot::naming::slot_network_for_vm(&js);
        if network.is_empty() || network == "host" || network == "bridge" {
            return json!({
                "ok": false,
                "code": "egress_network_missing",
                "error": "egress network missing; refusing host fallback",
            });
        }
        match self.engine.inspect_network(&network).await {
            Ok(Some(_)) => json!({ "ok": true, "network": network }),
            Ok(None) => json!({
                "ok": false,
                "code": "egress_network_missing",
                "error": "egress network missing; refusing host fallback",
                "network": network,
            }),
            Err(e) => json!({ "ok": false, "code": "docker_unavailable", "error": e.message }),
        }
    }
}

fn helper_container(
    env: &EnvMap,
    socket_exists: bool,
) -> Option<vm2_hostports::egress::HelperContainer> {
    let name = env.or("VM2API_CONTAINER_NAME", "").trim();
    let enabled = match env
        .or("KIN_EGRESS_RUNTIME", "")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "container" => true,
        "process" => false,
        _ => !name.is_empty() && socket_exists,
    };
    enabled.then(|| {
        let primary = env.or("VM2API_HOST_ROOT", "").trim();
        vm2_hostports::egress::HelperContainer {
            name: if name.is_empty() { "vm2api" } else { name }.to_owned(),
            platform: vm2_slot::egress::helper::native_docker_platform(std::env::consts::ARCH),
            host_root: if primary.is_empty() {
                env.or("KIN_HOST_ROOT", "").trim()
            } else {
                primary
            }
            .to_owned(),
        }
    })
}

#[cfg(test)]
fn proxy_tree(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("egress-resolve-{tag}-{}", std::process::id()));
    for dir in ["bin", "cluster-bin-amd64"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
        std::fs::write(root.join(dir).join("kin-proxy"), "").unwrap();
    }
    root
}

#[test]
fn old_default_kin_egress_path_resolves_to_kin_proxy() {
    let root = proxy_tree("old-default");
    let project = root.join("bin/kin-egress");
    for old in [
        "/opt/vm2api/bin/kin-egress",
        "/opt/kin-gateway/bin/kin-egress",
        project.to_str().unwrap(),
    ] {
        let pinned = EnvMap::from_pairs([("KIN_EGRESS_BIN", old)]);
        let rust = EnvMap::from_pairs([("KIN_EGRESS_BIN", old), ("KIN_EGRESS_ENGINE", "rust")]);
        let go = EnvMap::from_pairs([("KIN_EGRESS_BIN", old), ("KIN_EGRESS_ENGINE", "go")]);
        for env in [pinned, rust, go] {
            assert_eq!(
                resolve_egress_bin(&env, &root, false),
                (root.join("bin/kin-proxy"), false),
                "{old}"
            );
        }
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn go_engine_setting_no_longer_selects_the_go_program() {
    let root = proxy_tree("engine-go");
    std::fs::write(root.join("bin/kin-egress"), "").unwrap();
    let env = EnvMap::from_pairs([("KIN_EGRESS_ENGINE", "go")]);
    assert_eq!(
        resolve_egress_bin(&env, &root, false),
        (root.join("bin/kin-proxy"), false)
    );
    assert_eq!(
        resolve_egress_bin(&env, &root, true),
        (root.join("cluster-bin-amd64/kin-proxy"), false)
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn custom_egress_path_is_used_as_is_with_the_rust_config() {
    for path in [
        "/srv/custom/kin-egress",
        "/opt/vm2api/bin/kin-egress-next",
        "/srv/custom/kin-proxy",
    ] {
        for engine in ["rust", "go"] {
            let env = EnvMap::from_pairs([("KIN_EGRESS_BIN", path), ("KIN_EGRESS_ENGINE", engine)]);
            assert_eq!(
                resolve_egress_bin(&env, Path::new("/opt/vm2api"), false),
                (PathBuf::from(path), false),
                "{path} {engine}"
            );
        }
    }
}

#[test]
fn cluster_egress_override_stays_and_old_defaults_are_ignored() {
    let root = proxy_tree("cluster");
    let old = ("KIN_EGRESS_BIN", "/opt/vm2api/bin/kin-egress");
    let rust = (root.join("cluster-bin-amd64/kin-proxy"), false);
    assert_eq!(
        resolve_egress_bin(&EnvMap::from_pairs([old]), &root, true),
        rust
    );
    let project = root.join("cluster-bin-amd64/kin-egress");
    for pinned in [
        "/opt/vm2api/cluster-bin-amd64/kin-egress",
        "/opt/vm2api/bin/kin-egress",
        project.to_str().unwrap(),
    ] {
        let env = EnvMap::from_pairs([old, ("KIN_CLUSTER_EGRESS_BIN", pinned)]);
        assert_eq!(resolve_egress_bin(&env, &root, true), rust, "{pinned}");
    }
    let custom = "/srv/custom/kin-egress";
    let env = EnvMap::from_pairs([old, ("KIN_CLUSTER_EGRESS_BIN", custom)]);
    assert_eq!(
        resolve_egress_bin(&env, &root, true),
        (PathBuf::from(custom), false)
    );
    std::fs::remove_dir_all(root).unwrap();
}

/// The layout of the v2.0.261 ARM64 image: with no amd64 `kin-proxy` in `cluster-bin-amd64/`,
/// node slots get the control plane's own (aarch64) one. The image supplies the missing file
/// (`test/unit/proxy-packaging.test.mjs`).
#[test]
fn cluster_resolution_falls_back_to_the_native_program_without_an_amd64_one() {
    let root = proxy_tree("no-cluster-proxy");
    std::fs::remove_file(root.join("cluster-bin-amd64/kin-proxy")).unwrap();
    std::fs::write(root.join("cluster-bin-amd64/kin-egress"), "").unwrap();
    assert_eq!(
        resolve_egress_bin(&EnvMap::default(), &root, true),
        (root.join("bin/kin-proxy"), false)
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn compose_uses_sibling_helpers_unless_explicitly_overridden() {
    let named = ("VM2API_CONTAINER_NAME", "vm2api-green");
    let env = EnvMap::from_pairs([named]);
    assert_eq!(helper_container(&env, true).unwrap().name, named.1);
    assert!(helper_container(&env, false).is_none());
    let process = EnvMap::from_pairs([named, ("KIN_EGRESS_RUNTIME", "process")]);
    assert!(helper_container(&process, true).is_none());
    let forced = EnvMap::from_pairs([("KIN_EGRESS_RUNTIME", "container")]);
    assert_eq!(helper_container(&forced, false).unwrap().name, "vm2api");
}

#[tokio::test]
async fn bridge_recovery_recognizes_compose_helpers_without_gateway_pid_files() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use vm2_hostports::egress::{HelperStatus, VmEgress};

    let tmp = std::env::temp_dir().join(format!("egress-adopt-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let sock = tmp.join("docker.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let server = tokio::spawn(async move {
        for i in 0..41 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 2048];
            let n = stream.read(&mut request).await.unwrap();
            let line = String::from_utf8_lossy(&request[..n]);
            assert!(
                line.starts_with("GET ")
                    && line.contains(&format!("/containers/kin-cp-egress-px-{i}/json ")),
                "{line}"
            );
            let body = r#"{"State":{"Running":true,"Restarting":false,"Pid":99}}"#;
            let reply = format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    let env = EnvMap::from_pairs([("VM2API_CONTAINER_NAME", "vm2api-green")]);
    let exec = host_executor(&env, &tmp, Arc::new(Engine::unix(&sock, "")));
    for i in 0..41 {
        assert!(exec.helper_alive(&format!("px-{i}")).await);
    }
    server.await.unwrap();
    assert_eq!(exec.helper_status("px-0").await, HelperStatus::Pending);
    std::fs::remove_dir_all(tmp).unwrap();
}

/// The production exit executor of this host (`resolveEgressBin`, `KIN_EGRESS_CMD_PREFIX`,
/// `KIN_PROXY_INTERNAL_PROBE`).
pub fn host_executor(
    env: &EnvMap,
    project_root: &Path,
    engine: Arc<Engine<UnixConnector>>,
) -> Arc<vm2_hostports::egress::HostEgressExec> {
    let (bin, engine_go) = resolve_egress_bin(env, project_root, false);
    let prefix: Vec<String> = env
        .get("KIN_EGRESS_CMD_PREFIX")
        .unwrap_or("")
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    Arc::new(vm2_hostports::egress::EgressExec {
        container: helper_container(env, engine.connector().path.exists()),
        docker: vm2_hostports::egress::EngineEgressDocker(engine),
        host: vm2_hostports::egress::SystemHostNet {
            prefix: prefix.clone(),
            tool_dir: None,
        },
        procs: vm2_hostports::egress::SystemHostProcs {
            prefix,
            ..Default::default()
        },
        project_root: project_root.to_string_lossy().into_owned(),
        bin,
        engine_go,
        internal_probe_env: env.get("KIN_PROXY_INTERNAL_PROBE") == Some("1"),
        ops: vm2_slot::egress::NetOps::new(),
        poll: std::time::Duration::from_millis(50),
    })
}
