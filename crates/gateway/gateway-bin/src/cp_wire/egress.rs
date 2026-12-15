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
use std::sync::Arc;
use vm2_core::EnvMap;
use vm2_slot::docker_engine::{Engine, UnixConnector};
use vm2_slot::json_bridge::from_serde;

/// `resolveEgressBin({ projectRoot, cluster })` (egress.mjs:91): explicit env first, then the
/// first existing candidate (`cluster-bin-amd64/`, `<project>/bin`, `/opt/vm2api/bin`,
/// `/opt/kin-gateway/bin`). Engine `go` = kin-egress, else kin-proxy. Returns (bin, is_go).
pub fn resolve_egress_bin(env: &EnvMap, project_root: &Path, cluster: bool) -> (PathBuf, bool) {
    let get = |k: &str| env.get(k).map(str::trim).filter(|v| !v.is_empty());
    let engine_go = matches!(get("KIN_EGRESS_ENGINE"), Some("go"));
    // `isRustEgressBin` (egress.mjs:64): the file name decides, the engine setting only when it
    // names neither.
    let is_go = |bin: &str| {
        let base = Path::new(bin)
            .file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if base.starts_with("kin-proxy") {
            false
        } else if base.starts_with("kin-egress") {
            true
        } else {
            engine_go
        }
    };
    if cluster {
        if let Some(b) = get("KIN_CLUSTER_EGRESS_BIN") {
            return (PathBuf::from(b), is_go(b));
        }
    }
    if let Some(b) = get("KIN_EGRESS_BIN") {
        return (PathBuf::from(b), is_go(b));
    }
    let name = if engine_go { "kin-egress" } else { "kin-proxy" };
    let mut candidates = Vec::new();
    if cluster {
        candidates.push(project_root.join("cluster-bin-amd64").join(name));
    }
    candidates.push(project_root.join("bin").join(name));
    candidates.push(PathBuf::from(concat!("/opt", "/vm2api/bin")).join(name));
    candidates.push(PathBuf::from(concat!("/opt", "/kin-gateway/bin")).join(name));
    let bin = candidates
        .iter()
        .find(|p| p.exists())
        .cloned()
        .unwrap_or_else(|| candidates[0].clone());
    (bin, engine_go)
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
