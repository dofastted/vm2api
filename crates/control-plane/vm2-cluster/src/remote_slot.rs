//! Container lifecycle of node slots over the node's SSH Docker (`cluster/remote-slot.mjs`
//! `stopRemoteSlot` :2299, `destroyRemoteSlot` :2320, `releaseRemoteEgress` :1188,
//! `removeRemoteSlotDir`, the restart-policy update; `slot-migration-remote.mjs` preflight /
//! preserve / publish / rollback / finish).
//!
//! Every call goes through vm2-slot's Engine client on an SSH `direct-streamlocal` stream, so
//! the "gone only on an Engine 404 that names the container" rule (D12/X13) holds for node
//! slots too: an unreachable node is never "removed".

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use vm2_slot::docker_engine::{Engine, EngineError, Missing};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::kind::is_kvm_runtime;
use vm2_slot::naming::container_name;

use crate::docker_ssh::{SshDockerConnector, node_engine};
use crate::error::{ClusterError, ClusterResult};
use crate::manager::{ClusterManager, remote_slot_dir};
use crate::node_host::NodeHost;
use crate::remote_fs::run_remote;
use crate::ssh::link::Conn;
use crate::ssh::session::shell_quote;

/// `nodeSession(nodeId)`: ready link + host facts + Docker.
#[derive(Clone)]
pub struct NodeSession {
    pub node_id: String,
    pub conn: Conn,
    pub host: NodeHost,
    pub docker: Arc<Engine<SshDockerConnector>>,
}

impl NodeSession {
    pub async fn open(mgr: &Arc<ClusterManager>, node_id: &str) -> ClusterResult<Self> {
        let conn = mgr.conn(node_id)?;
        let host = mgr.remote_host(node_id).await?;
        Ok(Self {
            node_id: node_id.to_string(),
            docker: Arc::new(node_engine(&conn, "")),
            conn,
            host,
        })
    }
}

fn engine_err(e: EngineError) -> ClusterError {
    ClusterError::new(e.status, e.code, e.message)
}

/// `inspectContainerOrNull` as serde JSON.
pub async fn inspect(s: &NodeSession, name: &str) -> ClusterResult<Option<Value>> {
    let doc = s.docker.inspect_container(name).await.map_err(engine_err)?;
    Ok(doc.map(|d| crate::js::to_serde(&d)))
}

/// `failure(err)` → `{ ok: false, code, error }`.
pub fn failure(e: &ClusterError) -> Value {
    json!({"ok": false, "code": e.code, "error": e.message})
}

/// `stopRemoteSlot(vm)`.
pub async fn stop_remote_slot(mgr: &Arc<ClusterManager>, vm: &JsObject) -> Value {
    let r: ClusterResult<Value> = async {
        let node = vm_node_id(vm)
            .ok_or_else(|| ClusterError::new(400, "not_cluster_slot", "不是集群槽"))?;
        let s = NodeSession::open(mgr, &node).await?;
        let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
        let name = container_name(&id);
        let Some(info) = inspect(&s, &name).await? else {
            return Ok(json!({"ok": true, "action": "absent"}));
        };
        // A controller-confirmed stop can make the old CRAG seat eligible for reclaim.
        update_restart_policy(&s, &info, "no").await?;
        let kvm = is_kvm_runtime(&JsValue::Object(vm.clone()))
            || info
                .pointer("/Config/Labels/kin.vm.runtime")
                .and_then(Value::as_str)
                == Some("kvm");
        s.docker
            .container_action(&name, "stop", kvm.then_some(30))
            .await
            .map_err(engine_err)?;
        Ok(json!({"ok": true, "action": "stopped"}))
    }
    .await;
    r.unwrap_or_else(|e| failure(&e))
}

/// `updateRemoteSlotRestartPolicy(docker, info, policy)`: only when it differs.
pub async fn update_restart_policy(
    s: &NodeSession,
    info: &Value,
    policy: &str,
) -> ClusterResult<()> {
    if info
        .pointer("/HostConfig/RestartPolicy/Name")
        .and_then(Value::as_str)
        == Some(policy)
    {
        return Ok(());
    }
    let id = info.get("Id").and_then(Value::as_str).unwrap_or("");
    let body = crate::js::to_js(&json!({"RestartPolicy": {"Name": policy}}));
    s.docker
        .update_container(id, &body, Duration::from_secs(15))
        .await
        .map_err(engine_err)?;
    Ok(())
}

pub fn vm_node_id(vm: &JsObject) -> Option<String> {
    vm.get("node_id")
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string)
}

/// `destroyRemoteSlot(vm)`: container (Engine 404 = absent), its exit network, the node-side
/// slot tree and the local relays. `teardownConfirmed` only after all of that.
pub async fn destroy_remote_slot(mgr: &Arc<ClusterManager>, vm: &JsObject) -> Value {
    let r: ClusterResult<Value> = async {
        let node = vm_node_id(vm).ok_or_else(|| ClusterError::new(400, "not_cluster_slot", "不是集群槽"))?;
        let s = NodeSession::open(mgr, &node).await?;
        let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
        let name = container_name(&id);
        let info = inspect(&s, &name).await?;
        if let Some(i) = &info {
            s.docker.remove_container(&name, true, true).await.map_err(|e| {
                if e.is_missing(Missing::Container) {
                    ClusterError::new(409, "vm_teardown_unconfirmed", "容器在删除时消失")
                } else {
                    engine_err(e)
                }
            })?;
            let net = i.pointer("/HostConfig/NetworkMode").and_then(Value::as_str).unwrap_or("");
            release_remote_egress(&s, net).await?;
        }
        remove_remote_slot_dir(&s, &id).await?;
        mgr.drop_slot_relays(&id);
        Ok(json!({"ok": true, "action": if info.is_some() { "removed" } else { "absent" }, "teardownConfirmed": true}))
    }
    .await;
    r.unwrap_or_else(|e| failure(&e))
}

/// Pure fail-closed identity check for B4 deferred remote cleanup (`P1-C`):
/// refuses to destroy a remote container unless archived generation/identity matches.
pub fn verify_deferred_remote_identity(
    inspected: &Value,
    expected_container_id: Option<&str>,
    archived_at_ms: Option<i64>,
) -> ClusterResult<()> {
    let exp_cid = expected_container_id.filter(|c| !c.is_empty());
    if exp_cid.is_none() && archived_at_ms.is_none() {
        return Err(ClusterError::new(
            409,
            "remote_slot_identity_unverifiable",
            "归档记录缺少远端容器世代/归档时间，拒绝盲删可能复用的远端容器",
        ));
    }
    let live_cid = inspected.get("Id").and_then(Value::as_str).unwrap_or("");
    if let Some(exp) = exp_cid {
        if live_cid.is_empty() || live_cid != exp {
            return Err(ClusterError::new(
                409,
                "remote_slot_reused_generation_mismatch",
                "远端容器 ID 与归档记录不一致，疑似同名复用，拒绝清理",
            ));
        }
    }
    if let Some(arch_ms) = archived_at_ms {
        let Some(created_iso) = inspected.get("Created").and_then(Value::as_str) else {
            return Err(ClusterError::new(
                409,
                "remote_slot_created_time_missing",
                "远端容器缺少创建时间，无法确认早于归档时间，拒绝清理",
            ));
        };
        let Some(created_ms) = vm2_slot::lifecycle::parse_iso_ms(created_iso) else {
            return Err(ClusterError::new(
                409,
                "remote_slot_created_time_invalid",
                "远端容器创建时间格式无效，无法确认早于归档时间，拒绝清理",
            ));
        };
        if created_ms > arch_ms {
            return Err(ClusterError::new(
                409,
                "remote_slot_created_after_archive",
                "远端容器创建时间晚于归档时间，疑似同名复用，拒绝清理",
            ));
        }
    }
    Ok(())
}

/// Durable per-slot generation marker written by remote directory creation (`prepare_remote_dir`)
/// and required by B4 deferred remote cleanup before removing a remote slot directory (`P1-3`).
pub const REMOTE_SLOT_GEN_FILE: &str = ".kin-slot-gen";

/// Canonical shared per-slot remote flock path used by BOTH slot creation (`prepare_remote_dir` /
/// `prepare_remote_dir_script`) AND B4 deferred cleanup (`P1-3`).
pub fn remote_slot_lock_path(dir: &str, vm_id: &str) -> String {
    let parent = std::path::Path::new(dir)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "/tmp".to_owned());
    format!("{parent}/.kin-slot-{vm_id}.lock")
}

/// Build the creator-side remote directory preparation script (`P1-3`):
/// acquires the shared per-slot `flock`, creates the directory layout, and writes the durable
/// generation marker (`REMOTE_SLOT_GEN_FILE`) atomically inside the lock.
pub fn build_prepare_remote_dir_script(dir: &str, lock_path: &str, generation: &str) -> String {
    let d_q = shell_quote(dir);
    let l_q = shell_quote(lock_path);
    let gen_q = shell_quote(generation);
    format!(
        "set -eu; umask 077; \
         LOCK={l_q}; DIR={d_q}; GEN={gen_q}; \
         command -v flock >/dev/null 2>&1 || {{ echo LOCK_UNAVAILABLE >&2; exit 1; }}; \
         mkdir -p \"$(dirname \"$LOCK\")\"; \
         exec 9>\"$LOCK\"; \
         flock -w 15 9; \
         mkdir -p \"$DIR\" \"$DIR/run\" \"$DIR/cli-home\"; \
         chmod 700 \"$DIR\"; \
         if [ -n \"$GEN\" ]; then \
           printf '%s\\n' \"$GEN\" > \"$DIR/{REMOTE_SLOT_GEN_FILE}.tmp\"; \
           chmod 600 \"$DIR/{REMOTE_SLOT_GEN_FILE}.tmp\"; \
           mv -f \"$DIR/{REMOTE_SLOT_GEN_FILE}.tmp\" \"$DIR/{REMOTE_SLOT_GEN_FILE}\"; \
         elif [ ! -f \"$DIR/{REMOTE_SLOT_GEN_FILE}\" ]; then \
           NEW_GEN=$(cat /proc/sys/kernel/random/uuid 2>/dev/null || date +%s%N); \
           printf '%s\\n' \"$NEW_GEN\" > \"$DIR/{REMOTE_SLOT_GEN_FILE}.tmp\"; \
           chmod 600 \"$DIR/{REMOTE_SLOT_GEN_FILE}.tmp\"; \
           mv -f \"$DIR/{REMOTE_SLOT_GEN_FILE}.tmp\" \"$DIR/{REMOTE_SLOT_GEN_FILE}\"; \
         fi"
    )
}

/// Build ONE single atomic remote shell script (`P1-3`) that:
/// 1. **Requires** acquiring the shared per-slot `flock` (`remote_slot_lock_path`) — NEVER
///    proceeds if `flock` is unavailable or held by a concurrent creator;
/// 2. When `container_name` is given, **requires** Docker inspect to unambiguously confirm
///    container absence (`No such object`/`not found`) — NEVER treats a failed Docker lookup as
///    absence;
/// 3. **Requires** a regular, readable durable generation marker (`REMOTE_SLOT_GEN_FILE`) matching
///    `expected_generation` byte-for-byte — NEVER falls back to directory `mtime` or accepts a
///    missing/unreadable marker!
pub fn build_atomic_b4_dir_cleanup_script(
    dir: &str,
    lock_path: &str,
    container_name: Option<&str>,
    expected_generation: Option<&str>,
    docker_bin: Option<&str>,
) -> String {
    let Some(exp_gen) = expected_generation.map(str::trim).filter(|s| !s.is_empty()) else {
        return "echo MARKER_UNVERIFIABLE".to_owned();
    };
    let d_q = shell_quote(dir);
    let l_q = shell_quote(lock_path);
    let exp_q = shell_quote(exp_gen);
    let dbin_q = shell_quote(docker_bin.unwrap_or("docker"));
    let cname_check = if let Some(cn) = container_name.filter(|s| !s.is_empty()) {
        format!(
            "command -v {dbin_q} >/dev/null 2>&1 || {{ echo DOCKER_INSPECT_FAILED; exit 0; }}; \
             set +e; \
             INSPECT_OUT=$({dbin_q} inspect --format '{{{{.Id}}}}' {c} 2>&1); \
             INSPECT_RC=$?; \
             set -e; \
             if [ \"$INSPECT_RC\" -eq 0 ]; then echo CONTAINER_LIVE; exit 0; fi; \
             case \"$INSPECT_OUT\" in \
               *\"No such\"*|*\"no such\"*|*\"not found\"*|*\"Not Found\"*) ;; \
               *) echo DOCKER_INSPECT_FAILED; exit 0 ;; \
             esac; ",
            c = shell_quote(cn)
        )
    } else {
        String::new()
    };
    format!(
        "set -eu; \
         LOCK={l_q}; DIR={d_q}; EXP_GEN={exp_q}; \
         command -v flock >/dev/null 2>&1 || {{ echo LOCK_UNAVAILABLE; exit 0; }}; \
         mkdir -p \"$(dirname \"$LOCK\")\"; \
         exec 9>\"$LOCK\"; \
         flock -n 9 || {{ echo LOCKED; exit 0; }}; \
         if [ ! -e \"$DIR\" ]; then echo ABSENT; exit 0; fi; \
         {cname_check}\
         MARKER=\"$DIR/{REMOTE_SLOT_GEN_FILE}\"; \
         if [ ! -f \"$MARKER\" ] || [ -L \"$MARKER\" ]; then echo MARKER_MISSING; exit 0; fi; \
         set +e; \
         ACT_GEN=$(tr -d '\\r\\n' < \"$MARKER\" 2>/dev/null); \
         READ_RC=$?; \
         set -e; \
         if [ \"$READ_RC\" -ne 0 ] || [ -z \"$ACT_GEN\" ]; then echo MARKER_UNREADABLE; exit 0; fi; \
         if [ \"$ACT_GEN\" != \"$EXP_GEN\" ]; then echo MARKER_MISMATCH; exit 0; fi; \
         rm -rf \"$DIR\"; \
         echo REMOVED"
    )
}

/// Interpret the output of [`build_atomic_b4_dir_cleanup_script`] fail-closed.
pub fn parse_atomic_b4_dir_cleanup_outcome(stdout: &str) -> ClusterResult<bool> {
    let token = stdout
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    match token {
        "ABSENT" => Ok(false),
        "REMOVED" => Ok(true),
        "MARKER_MISSING" => Err(ClusterError::new(
            409,
            "remote_dir_marker_missing",
            "远端槽目录缺少世代标记文件，无法确认未被同名复用，延迟清理",
        )),
        "MARKER_UNREADABLE" => Err(ClusterError::new(
            409,
            "remote_dir_marker_unreadable",
            "远端槽目录世代标记不可读，拒绝盲删，延迟清理",
        )),
        "MARKER_MISMATCH" => Err(ClusterError::new(
            409,
            "remote_dir_marker_mismatch",
            "远端槽目录世代标记与归档世代不一致，疑似同名复用，拒绝清理",
        )),
        "CONTAINER_LIVE" => Err(ClusterError::new(
            409,
            "remote_slot_reused_generation_mismatch",
            "远端同名容器已重新出现，拒绝清理目录",
        )),
        "DOCKER_INSPECT_FAILED" => Err(ClusterError::new(
            502,
            "remote_docker_inspect_failed",
            "远端 Docker 容器检查失败，无法确认容器已消失，延迟清理",
        )),
        "LOCKED" => Err(ClusterError::new(
            409,
            "remote_dir_cleanup_locked",
            "远端槽目录创建/清理锁被占用，延迟清理",
        )),
        "LOCK_UNAVAILABLE" => Err(ClusterError::new(
            502,
            "remote_dir_lock_unavailable",
            "远端节点缺少 flock 锁工具，拒绝无锁清理，延迟清理",
        )),
        _ => Err(ClusterError::new(
            409,
            "remote_dir_identity_unverifiable",
            "无法确认远端槽目录世代，拒绝盲删，延迟清理",
        )),
    }
}

async fn remove_remote_slot_dir_if_verified(
    s: &NodeSession,
    vm_id: &str,
    expected_generation: Option<&str>,
) -> ClusterResult<bool> {
    let dir = remote_slot_dir(&s.host, vm_id);
    let lock_path = remote_slot_lock_path(&dir, vm_id);
    let cname = container_name(vm_id);
    let script = build_atomic_b4_dir_cleanup_script(
        &dir,
        &lock_path,
        Some(&cname),
        expected_generation,
        None,
    );
    let out = run_remote(
        &*s.conn.session,
        &script,
        Some(Duration::from_millis(30_000)),
        None,
    )
    .await?;
    parse_atomic_b4_dir_cleanup_outcome(&out)
}

/// Abstract backend for [`destroy_deferred_remote_slot_with_backend`] so B4 partial-retry flows
/// (including one-shot network removal failures after container removal, `P1-4`) can be unit-tested
/// cleanly without live SSH.
#[async_trait::async_trait]
pub trait DeferredRemoteBackend: Send + Sync {
    async fn inspect_container(&self, name: &str) -> ClusterResult<Option<Value>>;
    async fn remove_container_by_id(&self, live_cid: &str) -> ClusterResult<()>;
    async fn release_remote_egress(&self, network: &str) -> ClusterResult<Value>;
    async fn remove_remote_slot_dir_if_verified(
        &self,
        vm_id: &str,
        expected_generation: Option<&str>,
    ) -> ClusterResult<bool>;
    async fn persist_pending_network(&self, network: &str) -> ClusterResult<()>;
    fn drop_slot_relays(&self, vm_id: &str);
}

fn is_reclaimable_remote_network(net: &str) -> bool {
    let trimmed = net.trim();
    !trimmed.is_empty() && !matches!(trimmed, "default" | "bridge" | "host" | "none")
}

/// Core B4 deferred-remote teardown state machine (`P1-3` + `P1-4`):
/// - Inspects remote container; if present, verifies identity, **persists** any reclaimable
///   remote egress network identity BEFORE removing the container (so a retry after failed
///   network removal still knows which network to clean!), removes container by immutable ID,
///   releases the network, and removes the remote directory under shared flock + generation marker.
/// - If the container is already absent (e.g. partial retry after container removal succeeded and
///   network removal failed), STILL executes/confirms `release_remote_egress` for any
///   `persisted_pending_network` BEFORE proceeding to directory cleanup and confirmed teardown!
pub async fn destroy_deferred_remote_slot_with_backend<B: DeferredRemoteBackend>(
    backend: &B,
    vm_id: &str,
    expected_container_id: Option<&str>,
    expected_generation: Option<&str>,
    archived_at_ms: Option<i64>,
    persisted_pending_network: Option<&str>,
) -> Value {
    let r: ClusterResult<Value> = async {
        let name = container_name(vm_id);
        let info = backend.inspect_container(&name).await?;
        let dir_generation = expected_generation
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(i) = &info {
            verify_deferred_remote_identity(i, expected_container_id, archived_at_ms)?;
            let live_cid = i
                .get("Id")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .ok_or_else(|| {
                    ClusterError::new(
                        409,
                        "remote_slot_id_missing",
                        "远端容器缺少不可变容器 ID，拒绝按名称删除",
                    )
                })?;
            let net = i
                .pointer("/HostConfig/NetworkMode")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            // P1-4 (N5): Durably persist the verified remote network identity BEFORE removing
            // the container so a partial-failure retry still removes/confirms it!
            if is_reclaimable_remote_network(net) {
                backend.persist_pending_network(net).await?;
            }
            // P1-3: Remove strictly by immutable inspected container ID (never reusable name!).
            backend.remove_container_by_id(live_cid).await?;
            if is_reclaimable_remote_network(net) {
                backend.release_remote_egress(net).await?;
            }
            backend
                .remove_remote_slot_dir_if_verified(vm_id, dir_generation.as_deref())
                .await?;
        } else {
            // Container already absent: if an earlier attempt persisted a pending remote network
            // before removing the container (P1-4), we MUST still release/confirm that network
            // before reporting confirmed teardown and clearing B4!
            if let Some(net) =
                persisted_pending_network.filter(|n| is_reclaimable_remote_network(n))
            {
                backend.release_remote_egress(net).await?;
            }
            backend
                .remove_remote_slot_dir_if_verified(vm_id, dir_generation.as_deref())
                .await?;
        }
        backend.drop_slot_relays(vm_id);
        Ok(json!({
            "ok": true,
            "action": if info.is_some() { "removed" } else { "absent" },
            "teardownConfirmed": true,
        }))
    }
    .await;
    r.unwrap_or_else(|e| failure(&e))
}

struct NodeSessionB4Backend<'a, F>
where
    F: Fn(&str) -> Result<(), String> + Send + Sync,
{
    mgr: &'a Arc<ClusterManager>,
    session: &'a NodeSession,
    persist_net: F,
}

#[async_trait::async_trait]
impl<F> DeferredRemoteBackend for NodeSessionB4Backend<'_, F>
where
    F: Fn(&str) -> Result<(), String> + Send + Sync,
{
    async fn inspect_container(&self, name: &str) -> ClusterResult<Option<Value>> {
        inspect(self.session, name).await
    }
    async fn remove_container_by_id(&self, live_cid: &str) -> ClusterResult<()> {
        self.session
            .docker
            .remove_container(live_cid, true, true)
            .await
            .map_err(|e| {
                if e.is_missing(Missing::Container) {
                    ClusterError::new(409, "vm_teardown_unconfirmed", "容器在删除时消失或已被替换")
                } else {
                    engine_err(e)
                }
            })
    }
    async fn release_remote_egress(&self, network: &str) -> ClusterResult<Value> {
        release_remote_egress(self.session, network).await
    }
    async fn remove_remote_slot_dir_if_verified(
        &self,
        vm_id: &str,
        expected_generation: Option<&str>,
    ) -> ClusterResult<bool> {
        remove_remote_slot_dir_if_verified(self.session, vm_id, expected_generation).await
    }
    async fn persist_pending_network(&self, network: &str) -> ClusterResult<()> {
        (self.persist_net)(network).map_err(|e| {
            ClusterError::new(
                500,
                "b4_pending_network_persist_failed",
                format!("持久化远端网络待清理标记失败: {e}"),
            )
        })
    }
    fn drop_slot_relays(&self, vm_id: &str) {
        self.mgr.drop_slot_relays(vm_id);
    }
}

/// Archived identity + partial-retry context for [`destroy_deferred_remote_slot`].
#[derive(Clone, Copy, Debug, Default)]
pub struct DeferredRemoteSpec<'a> {
    pub expected_container_id: Option<&'a str>,
    pub expected_generation: Option<&'a str>,
    pub archived_at_ms: Option<i64>,
    pub persisted_pending_network: Option<&'a str>,
}

/// Safe B4 deferred-remote cleanup (`P1-3` + `P1-4`).
pub async fn destroy_deferred_remote_slot<F>(
    mgr: &Arc<ClusterManager>,
    vm_id: &str,
    node_id: &str,
    spec: DeferredRemoteSpec<'_>,
    persist_pending_network: F,
) -> Value
where
    F: Fn(&str) -> Result<(), String> + Send + Sync,
{
    let s = match NodeSession::open(mgr, node_id).await {
        Ok(s) => s,
        Err(e) => return failure(&e),
    };
    let backend = NodeSessionB4Backend {
        mgr,
        session: &s,
        persist_net: persist_pending_network,
    };
    destroy_deferred_remote_slot_with_backend(
        &backend,
        vm_id,
        spec.expected_container_id,
        spec.expected_generation,
        spec.archived_at_ms,
        spec.persisted_pending_network,
    )
    .await
}

/// `removeRemoteSlotDir(vm, session)`.
pub async fn remove_remote_slot_dir(s: &NodeSession, vm_id: &str) -> ClusterResult<()> {
    let dir = remote_slot_dir(&s.host, vm_id);
    run_remote(
        &*s.conn.session,
        &format!("rm -rf {}", shell_quote(&dir)),
        Some(Duration::from_millis(60_000)),
        None,
    )
    .await?;
    Ok(())
}

/// `releaseRemoteEgress(session, networkMode)`: only an owned, empty exit network loses its
/// helper container, iptables rows, network and config dir. Other networks are left alone.
pub async fn release_remote_egress(s: &NodeSession, network: &str) -> ClusterResult<Value> {
    if network.is_empty() {
        return Ok(json!({"released": false}));
    }
    let Some(info) = s
        .docker
        .inspect_network(network)
        .await
        .map_err(engine_err)?
    else {
        return Ok(json!({"released": false}));
    };
    let info = crate::js::to_serde(&info);
    let owned = info
        .pointer("/Labels/kin.egress.vm")
        .is_some_and(|v| v.as_str().is_some_and(|x| !x.is_empty()))
        || network.starts_with("kin-eg-");
    if !owned {
        return Ok(json!({"released": false}));
    }
    if info
        .get("Containers")
        .and_then(Value::as_object)
        .is_some_and(|c| !c.is_empty())
    {
        return Ok(json!({"released": false, "reason": "in_use"}));
    }
    // Per-slot exits (`kin-<id>-net`): helper `kin-<id>-egress`, config `<slot>/egress`.
    if let Some(vm_id) = info
        .pointer("/Labels/kin.egress.vm")
        .and_then(Value::as_str)
    {
        let helper = format!("{}-egress", container_name(vm_id));
        if s.docker
            .inspect_container(&helper)
            .await
            .map_err(engine_err)?
            .is_some()
        {
            s.docker
                .remove_container(&helper, true, true)
                .await
                .map_err(engine_err)?;
        }
    }
    s.docker.remove_network(network).await.map_err(engine_err)?;
    Ok(json!({"released": true, "network": network}))
}

/// The slot's local relay sockets and the node-side directory (`prepareRemoteDir`).
/// P1-3: Acquires the shared per-slot `flock` (`remote_slot_lock_path`) and writes the durable
/// generation marker (`REMOTE_SLOT_GEN_FILE`) atomically so B4 deferred cleanup can never delete
/// a newly created or overlapping slot directory!
pub async fn prepare_remote_dir(s: &NodeSession, vm_id: &str) -> ClusterResult<String> {
    let dir = remote_slot_dir(&s.host, vm_id);
    let lock_path = remote_slot_lock_path(&dir, vm_id);
    let script = build_prepare_remote_dir_script(&dir, &lock_path, "");
    run_remote(
        &*s.conn.session,
        &script,
        Some(Duration::from_millis(30_000)),
        None,
    )
    .await?;
    Ok(dir)
}

#[cfg(test)]
mod p1_c_tests {
    use super::*;

    #[test]
    fn p1_c_verify_deferred_remote_identity_refuses_reused_or_unverifiable_containers() {
        let arch_ms = vm2_slot::lifecycle::parse_iso_ms("2026-01-01T12:00:00Z").unwrap();

        // Matching container ID + Created before archive -> OK
        let ok_inspected = json!({
            "Id": "ctr-old-1",
            "Created": "2026-01-01T11:00:00Z",
        });
        assert!(
            verify_deferred_remote_identity(&ok_inspected, Some("ctr-old-1"), Some(arch_ms))
                .is_ok()
        );

        // Mismatched container ID -> 409 remote_slot_reused_generation_mismatch
        let reused_cid = json!({
            "Id": "ctr-new-reused",
            "Created": "2026-01-01T11:00:00Z",
        });
        let err = verify_deferred_remote_identity(&reused_cid, Some("ctr-old-1"), Some(arch_ms))
            .unwrap_err();
        assert_eq!(err.code, "remote_slot_reused_generation_mismatch");

        // Created AFTER archive -> 409 remote_slot_created_after_archive
        let newer = json!({
            "Id": "ctr-old-1",
            "Created": "2026-01-01T12:05:00Z",
        });
        let err = verify_deferred_remote_identity(&newer, None, Some(arch_ms)).unwrap_err();
        assert_eq!(err.code, "remote_slot_created_after_archive");

        // Neither container ID nor archive timestamp -> 409 remote_slot_identity_unverifiable
        let err = verify_deferred_remote_identity(&ok_inspected, None, None).unwrap_err();
        assert_eq!(err.code, "remote_slot_identity_unverifiable");

        // P1-3 (Round 7): Real shell script tests for shared creator flock, fail-closed Docker
        // inspect, durable generation marker (NO mtime fallback!), and matching creator generation.
        let tmp = std::env::temp_dir().join(format!(
            "vm2-b4-script-r7-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let slot_dir = tmp.join("vm-b4-r7");
        let lock_path = remote_slot_lock_path(slot_dir.to_str().unwrap(), "vm-b4-r7");

        // Fake docker binaries:
        // (a) `docker_err`: daemon connection failure (exit 1, NOT "No such object") -> MUST defer!
        // (b) `docker_absent`: unambiguous "Error: No such object" (exit 1) -> confirmed absent!
        let docker_err = tmp.join("fake-docker-err");
        let docker_absent = tmp.join("fake-docker-absent");
        std::fs::write(
            &docker_err,
            "#!/bin/sh\necho 'Cannot connect to the Docker daemon at unix:///var/run/docker.sock' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::write(
            &docker_absent,
            "#!/bin/sh\necho 'Error: No such object: kin-vm-b4-r7' >&2\nexit 1\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&docker_err, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::set_permissions(&docker_absent, std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }

        // 1. Directory WITHOUT `.kin-slot-gen` marker MUST defer (`remote_dir_marker_missing`) —
        // NEVER fall back to directory mtime!
        std::fs::create_dir_all(&slot_dir).unwrap();
        let script_no_marker = build_atomic_b4_dir_cleanup_script(
            slot_dir.to_str().unwrap(),
            &lock_path,
            Some("kin-vm-b4-r7"),
            Some("gen-creator-1"),
            Some(docker_absent.to_str().unwrap()),
        );
        let out_nm = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script_no_marker)
            .output()
            .unwrap();
        assert_eq!(
            parse_atomic_b4_dir_cleanup_outcome(&String::from_utf8_lossy(&out_nm.stdout))
                .unwrap_err()
                .code,
            "remote_dir_marker_missing"
        );
        assert!(slot_dir.exists(), "dir without marker must NOT be deleted");

        // 2. Creator prepares directory with durable generation marker `gen-creator-1` under the
        // shared per-slot flock!
        let prep_script = build_prepare_remote_dir_script(
            slot_dir.to_str().unwrap(),
            &lock_path,
            "gen-creator-1",
        );
        let prep_out = std::process::Command::new("sh")
            .arg("-c")
            .arg(&prep_script)
            .output()
            .unwrap();
        assert!(
            prep_out.status.success(),
            "prepare script failed: {}",
            String::from_utf8_lossy(&prep_out.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(slot_dir.join(REMOTE_SLOT_GEN_FILE))
                .unwrap()
                .trim(),
            "gen-creator-1"
        );

        // 3. Creator overlap / shared flock contention: holding an exclusive flock on `lock_path`
        // causes B4 cleanup to defer (`remote_dir_cleanup_locked`) without deleting `slot_dir`!
        let mut locker = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                "exec 9>{}; flock -x 9; echo LOCKED_READY; exec sleep 10",
                shell_quote(&lock_path)
            ))
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        {
            use std::io::BufRead;
            let mut reader = std::io::BufReader::new(locker.stdout.take().unwrap());
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            assert!(line.contains("LOCKED_READY"), "locker ready line: {line}");
        }
        let out_locked = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script_no_marker)
            .output()
            .unwrap();
        let _ = locker.kill();
        let _ = locker.wait();
        assert_eq!(
            parse_atomic_b4_dir_cleanup_outcome(&String::from_utf8_lossy(&out_locked.stdout))
                .unwrap_err()
                .code,
            "remote_dir_cleanup_locked"
        );
        assert!(slot_dir.exists(), "locked dir must NOT be deleted");

        // 4. Failed Docker inspect MUST defer (`remote_docker_inspect_failed`), NEVER treated as absent!
        let script_docker_err = build_atomic_b4_dir_cleanup_script(
            slot_dir.to_str().unwrap(),
            &lock_path,
            Some("kin-vm-b4-r7"),
            Some("gen-creator-1"),
            Some(docker_err.to_str().unwrap()),
        );
        let out_derr = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script_docker_err)
            .output()
            .unwrap();
        assert_eq!(
            parse_atomic_b4_dir_cleanup_outcome(&String::from_utf8_lossy(&out_derr.stdout))
                .unwrap_err()
                .code,
            "remote_docker_inspect_failed"
        );
        assert!(
            slot_dir.exists(),
            "dir must NOT be deleted when docker inspect fails"
        );

        // 5. Mismatched generation (creator overwrote dir with `gen-creator-2`) -> deferred!
        let script_mismatch = build_atomic_b4_dir_cleanup_script(
            slot_dir.to_str().unwrap(),
            &lock_path,
            Some("kin-vm-b4-r7"),
            Some("gen-old-archived"),
            Some(docker_absent.to_str().unwrap()),
        );
        let out_mm = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script_mismatch)
            .output()
            .unwrap();
        assert_eq!(
            parse_atomic_b4_dir_cleanup_outcome(&String::from_utf8_lossy(&out_mm.stdout))
                .unwrap_err()
                .code,
            "remote_dir_marker_mismatch"
        );
        assert!(slot_dir.exists(), "mismatched generation dir must remain");

        // 6. Matching generation + confirmed Docker absence + shared flock acquired -> REMOVED!
        let out_ok = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script_no_marker)
            .output()
            .unwrap();
        assert!(
            parse_atomic_b4_dir_cleanup_outcome(&String::from_utf8_lossy(&out_ok.stdout)).unwrap(),
            "verified matching creator generation must be removed atomically"
        );
        assert!(!slot_dir.exists(), "verified dir must be removed");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn p1_4_b4_partial_retry_persists_network_before_container_remove_and_retries_network_when_absent()
     {
        use parking_lot::Mutex as SyncMutex;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct FakeB4Backend {
            container_present: AtomicBool,
            fail_network_release: AtomicBool,
            persisted_network: SyncMutex<Option<String>>,
            events: SyncMutex<Vec<String>>,
        }

        #[async_trait::async_trait]
        impl DeferredRemoteBackend for FakeB4Backend {
            async fn inspect_container(&self, _name: &str) -> ClusterResult<Option<Value>> {
                if self.container_present.load(Ordering::Acquire) {
                    Ok(Some(json!({
                        "Id": "ctr-b4-orig",
                        "Created": "2026-01-01T11:00:00Z",
                        "HostConfig": { "NetworkMode": "kin-vm-b4-net" }
                    })))
                } else {
                    Ok(None)
                }
            }
            async fn remove_container_by_id(&self, live_cid: &str) -> ClusterResult<()> {
                self.events
                    .lock()
                    .push(format!("remove_container:{live_cid}"));
                self.container_present.store(false, Ordering::Release);
                Ok(())
            }
            async fn release_remote_egress(&self, network: &str) -> ClusterResult<Value> {
                self.events
                    .lock()
                    .push(format!("release_network:{network}"));
                if self.fail_network_release.load(Ordering::Acquire) {
                    return Err(ClusterError::new(
                        502,
                        "docker_network_remove_failed",
                        "simulated transient network removal error",
                    ));
                }
                Ok(json!({ "released": true, "network": network }))
            }
            async fn remove_remote_slot_dir_if_verified(
                &self,
                vm_id: &str,
                _expected_generation: Option<&str>,
            ) -> ClusterResult<bool> {
                self.events.lock().push(format!("remove_dir:{vm_id}"));
                Ok(true)
            }
            async fn persist_pending_network(&self, network: &str) -> ClusterResult<()> {
                self.events
                    .lock()
                    .push(format!("persist_network:{network}"));
                *self.persisted_network.lock() = Some(network.to_owned());
                Ok(())
            }
            fn drop_slot_relays(&self, vm_id: &str) {
                self.events.lock().push(format!("drop_relays:{vm_id}"));
            }
        }

        let arch_ms = vm2_slot::lifecycle::parse_iso_ms("2026-01-01T12:00:00Z").unwrap();
        let backend = FakeB4Backend {
            container_present: AtomicBool::new(true),
            fail_network_release: AtomicBool::new(true),
            persisted_network: SyncMutex::new(None),
            events: SyncMutex::new(Vec::new()),
        };

        // Attempt 1: container present; network persisted BEFORE container removal; network removal fails!
        let r1 = destroy_deferred_remote_slot_with_backend(
            &backend,
            "vm-b4-net-retry",
            Some("ctr-b4-orig"),
            Some("gen-b4-1"),
            Some(arch_ms),
            None,
        )
        .await;
        assert_eq!(
            r1["ok"],
            json!(false),
            "attempt 1 must fail on network error"
        );
        assert!(
            !backend.container_present.load(Ordering::Acquire),
            "container was already removed on attempt 1"
        );
        let persisted = backend.persisted_network.lock().clone();
        assert_eq!(
            persisted.as_deref(),
            Some("kin-vm-b4-net"),
            "P1-4: network MUST be durably persisted BEFORE container removal"
        );
        let ev1 = backend.events.lock().clone();
        let pos_persist = ev1
            .iter()
            .position(|e| e == "persist_network:kin-vm-b4-net")
            .unwrap();
        let pos_rm_ctr = ev1
            .iter()
            .position(|e| e == "remove_container:ctr-b4-orig")
            .unwrap();
        assert!(
            pos_persist < pos_rm_ctr,
            "persist_network must happen BEFORE remove_container: {ev1:?}"
        );

        // Attempt 2: container is NOW ABSENT, network removal STILL fails -> MUST STILL try
        // network removal and fail (NOT skip network and clear B4!).
        backend.events.lock().clear();
        let r2 = destroy_deferred_remote_slot_with_backend(
            &backend,
            "vm-b4-net-retry",
            Some("ctr-b4-orig"),
            Some("gen-b4-1"),
            Some(arch_ms),
            persisted.as_deref(),
        )
        .await;
        assert_eq!(
            r2["ok"],
            json!(false),
            "P1-4: retry must NOT report ok while persisted network removal still fails: {r2:?}"
        );
        assert!(
            backend
                .events
                .lock()
                .iter()
                .any(|e| e == "release_network:kin-vm-b4-net"),
            "P1-4: retry must attempt release_remote_egress even when container is absent"
        );

        // Attempt 3: network removal now succeeds -> removes persisted network, cleans dir, confirms teardown!
        backend.events.lock().clear();
        backend.fail_network_release.store(false, Ordering::Release);
        let r3 = destroy_deferred_remote_slot_with_backend(
            &backend,
            "vm-b4-net-retry",
            Some("ctr-b4-orig"),
            Some("gen-b4-1"),
            Some(arch_ms),
            persisted.as_deref(),
        )
        .await;
        assert_eq!(
            r3["ok"],
            json!(true),
            "attempt 3 should confirm teardown: {r3:?}"
        );
        assert_eq!(r3["teardownConfirmed"], json!(true));
        let ev3 = backend.events.lock().clone();
        assert_eq!(
            ev3,
            vec![
                "release_network:kin-vm-b4-net",
                "remove_dir:vm-b4-net-retry",
                "drop_relays:vm-b4-net-retry",
            ]
        );
    }
}
