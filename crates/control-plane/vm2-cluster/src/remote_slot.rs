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
        let generation = crate::node_boot::vm_slot_generation(&JsValue::Object(vm.clone()));
        remove_remote_slot_dir(&s, &id, generation.as_deref()).await?;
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

// Keep the retirement fence outside the deleted tree. An SSH command already queued
// behind cleanup can arrive on a fresh connection, with no Prepared cache entry.
pub(crate) fn retired_generation_path(lock: &str, generation: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(generation.trim().as_bytes());
    format!("{lock}.retired-{digest:x}")
}

/// Build the creator-side remote directory preparation script (`P1-3`):
/// acquires the shared per-slot `flock`, creates the directory layout, and writes the durable
/// generation marker (`REMOTE_SLOT_GEN_FILE`) atomically inside the lock.
pub fn build_prepare_remote_dir_script(dir: &str, lock_path: &str, generation: &str) -> String {
    let d_q = shell_quote(dir);
    let l_q = shell_quote(lock_path);
    let gen_q = shell_quote(generation);
    let retired = shell_quote(&retired_generation_path(lock_path, generation));
    format!(
        "set -eu; umask 077; \
         LOCK={l_q}; DIR={d_q}; GEN={gen_q}; \
         command -v flock >/dev/null 2>&1 || {{ echo LOCK_UNAVAILABLE >&2; exit 1; }}; \
         mkdir -p \"$(dirname \"$LOCK\")\"; \
         exec 9>\"$LOCK\"; \
         flock -w 15 9; \
         if [ -e {retired} ]; then echo MARKER_RETIRED >&2; exit 1; fi; \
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

/// Build ONE single atomic remote shell script (`P1-3`) that verifies the remote slot directory's
/// durable generation marker under the shared per-slot `flock` **BEFORE** any destructive container
/// or network removal begins.
pub fn build_verify_remote_dir_generation_script(
    dir: &str,
    lock_path: &str,
    expected_generation: Option<&str>,
) -> String {
    let Some(exp_gen) = expected_generation.map(str::trim).filter(|s| !s.is_empty()) else {
        return "echo MARKER_UNVERIFIABLE".to_owned();
    };
    let d_q = shell_quote(dir);
    let l_q = shell_quote(lock_path);
    let exp_q = shell_quote(exp_gen);
    format!(
        "set -eu; \
         LOCK={l_q}; DIR={d_q}; EXP_GEN={exp_q}; \
         command -v flock >/dev/null 2>&1 || {{ echo LOCK_UNAVAILABLE; exit 0; }}; \
         mkdir -p \"$(dirname \"$LOCK\")\"; \
         exec 9>\"$LOCK\"; \
         flock -n 9 || {{ echo LOCKED; exit 0; }}; \
         if [ ! -e \"$DIR\" ]; then echo ABSENT; exit 0; fi; \
         MARKER=\"$DIR/{REMOTE_SLOT_GEN_FILE}\"; \
         if [ ! -f \"$MARKER\" ] || [ -L \"$MARKER\" ]; then echo MARKER_MISSING; exit 0; fi; \
         set +e; \
         ACT_GEN=$(tr -d '\\r\\n' < \"$MARKER\" 2>/dev/null); \
         READ_RC=$?; \
         set -e; \
         if [ \"$READ_RC\" -ne 0 ] || [ -z \"$ACT_GEN\" ]; then echo MARKER_UNREADABLE; exit 0; fi; \
         if [ \"$ACT_GEN\" != \"$EXP_GEN\" ]; then echo MARKER_MISMATCH; exit 0; fi; \
         echo MATCH"
    )
}

/// Outcome of [`build_verify_remote_dir_generation_script`] (`P1-2`): strictly distinguishes a
/// verified on-disk generation match from an absent directory so an absent directory is NEVER
/// treated as a generation match when a live container exists without an archived container ID!
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteDirGenerationCheck {
    Matched,
    Absent,
}

/// Interpret the output of [`build_verify_remote_dir_generation_script`] fail-closed.
pub fn parse_verify_remote_dir_generation_outcome(
    stdout: &str,
) -> ClusterResult<RemoteDirGenerationCheck> {
    let token = stdout
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    match token {
        "MATCH" => Ok(RemoteDirGenerationCheck::Matched),
        "ABSENT" => Ok(RemoteDirGenerationCheck::Absent),
        other => {
            parse_atomic_b4_dir_cleanup_outcome(other).map(|_| RemoteDirGenerationCheck::Matched)
        }
    }
}

/// Build ONE single atomic remote shell script (`P1-2` + `P1-3`) that:
/// 1. **Requires** acquiring the shared per-slot `flock` (`remote_slot_lock_path`) — NEVER
///    proceeds if `flock` is unavailable or held by a concurrent creator;
/// 2. When `container_name` is given, **requires** Docker inspect to unambiguously confirm
///    container absence naming the exact target container (end-anchored — prefix-sharing names
///    like `No such object: kin-A2` or `No such container: kin-A-egress` NEVER match `kin-A`, and
///    generic errors like `dial unix /var/run/docker.sock: connect: no such file or directory` or
///    `context not found` always defer!);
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
    let retired = shell_quote(&retired_generation_path(lock_path, exp_gen));
    let cname_check = if let Some(cn) = container_name.filter(|s| !s.is_empty()) {
        format!(
            "CNAME={c}; \
             command -v {dbin_q} >/dev/null 2>&1 || {{ echo DOCKER_INSPECT_FAILED; exit 0; }}; \
             set +e; \
             INSPECT_OUT=$({dbin_q} inspect --format '{{{{.Id}}}}' \"$CNAME\" 2>&1); \
             INSPECT_RC=$?; \
             set -e; \
             if [ \"$INSPECT_RC\" -eq 0 ]; then echo CONTAINER_LIVE; exit 0; fi; \
             MATCHED_MISSING=0; \
             OLD_IFS=\"$IFS\"; IFS='\n'; \
             for LINE in $INSPECT_OUT; do \
               LINE=$(printf '%s' \"$LINE\" | tr -d '\\r'); \
               case \"$LINE\" in \
                 *\"No such container: $CNAME\"|*\"No such object: $CNAME\"|*\"no such container: $CNAME\"|*\"no such object: $CNAME\") MATCHED_MISSING=1 ;; \
               esac; \
             done; \
             IFS=\"$OLD_IFS\"; \
             if [ \"$MATCHED_MISSING\" -ne 1 ]; then echo DOCKER_INSPECT_FAILED; exit 0; fi; ",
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
         if [ ! -e \"$DIR\" ]; then mkdir -p {retired}; echo ABSENT; exit 0; fi; \
         {cname_check}\
         MARKER=\"$DIR/{REMOTE_SLOT_GEN_FILE}\"; \
         if [ ! -f \"$MARKER\" ] || [ -L \"$MARKER\" ]; then echo MARKER_MISSING; exit 0; fi; \
         set +e; \
         ACT_GEN=$(tr -d '\\r\\n' < \"$MARKER\" 2>/dev/null); \
         READ_RC=$?; \
         set -e; \
         if [ \"$READ_RC\" -ne 0 ] || [ -z \"$ACT_GEN\" ]; then echo MARKER_UNREADABLE; exit 0; fi; \
         if [ \"$ACT_GEN\" != \"$EXP_GEN\" ]; then echo MARKER_MISMATCH; exit 0; fi; \
         mkdir -p {retired}; \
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

async fn verify_remote_slot_dir_generation(
    s: &NodeSession,
    vm_id: &str,
    expected_generation: Option<&str>,
) -> ClusterResult<RemoteDirGenerationCheck> {
    let dir = remote_slot_dir(&s.host, vm_id);
    let lock_path = remote_slot_lock_path(&dir, vm_id);
    let script = build_verify_remote_dir_generation_script(&dir, &lock_path, expected_generation);
    let out = run_remote(
        &*s.conn.session,
        &script,
        Some(Duration::from_millis(30_000)),
        None,
    )
    .await?;
    parse_verify_remote_dir_generation_outcome(&out)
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

/// Verified immutable remote network identity persisted before container removal (`P1-4`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingRemoteNetwork {
    pub id: String,
    pub name: String,
    pub owner_vm_id: Option<String>,
    pub shared: bool,
}

impl PendingRemoteNetwork {
    pub fn to_json(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("id".into(), json!(self.id));
        obj.insert("name".into(), json!(self.name));
        if let Some(ref owner) = self.owner_vm_id {
            obj.insert("owner_vm_id".into(), json!(owner));
        }
        obj.insert("shared".into(), json!(self.shared));
        Value::Object(obj)
    }

    /// Parse persisted `pending_network` marker strictly (rejects name-only legacy strings that
    /// lack an immutable network ID so a same-name replacement network can never be deleted!).
    pub fn from_json(v: &Value) -> ClusterResult<Option<Self>> {
        if v.is_null() {
            return Ok(None);
        }
        if let Some(obj) = v.as_object() {
            let id = obj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    ClusterError::new(
                        409,
                        "remote_network_identity_unverifiable",
                        "持久化远端网络缺少不可变网络 ID，拒绝按名称删除",
                    )
                })?;
            let name = obj
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    ClusterError::new(
                        409,
                        "remote_network_identity_unverifiable",
                        "持久化远端网络缺少名称，拒绝清理",
                    )
                })?;
            let owner_vm_id = obj
                .get("owner_vm_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let shared = obj.get("shared").and_then(Value::as_bool).unwrap_or(false);
            return Ok(Some(Self {
                id: id.to_owned(),
                name: name.to_owned(),
                owner_vm_id,
                shared,
            }));
        }
        if let Some(s) = v.as_str().map(str::trim) {
            if s.is_empty() {
                return Ok(None);
            }
            return Err(ClusterError::new(
                409,
                "remote_network_identity_unverifiable",
                "持久化远端网络仅含可复用名称而无不可变网络 ID，拒绝按名称删除",
            ));
        }
        Err(ClusterError::new(
            409,
            "remote_network_identity_unverifiable",
            "持久化远端网络格式无效，拒绝清理",
        ))
    }
}

/// Abstract backend for [`destroy_deferred_remote_slot_with_backend`] so B4 guard ordering and
/// partial-retry flows (`P1-3` + `P1-4`) can be unit-tested cleanly without live SSH.
#[async_trait::async_trait]
pub trait DeferredRemoteBackend: Send + Sync {
    async fn inspect_container(&self, name: &str) -> ClusterResult<Option<Value>>;
    async fn inspect_network(&self, id_or_name: &str) -> ClusterResult<Option<Value>>;
    async fn verify_remote_slot_dir_generation(
        &self,
        vm_id: &str,
        expected_generation: Option<&str>,
    ) -> ClusterResult<RemoteDirGenerationCheck>;
    async fn remove_container_by_id(&self, live_cid: &str) -> ClusterResult<()>;
    async fn release_remote_egress_verified(
        &self,
        vm_id: &str,
        network: &PendingRemoteNetwork,
    ) -> ClusterResult<Value>;
    async fn remove_remote_slot_dir_if_verified(
        &self,
        vm_id: &str,
        expected_generation: Option<&str>,
    ) -> ClusterResult<bool>;
    async fn persist_pending_network(&self, network: &PendingRemoteNetwork) -> ClusterResult<()>;
    fn drop_slot_relays(&self, vm_id: &str);
}

fn is_reclaimable_remote_network(net: &str) -> bool {
    let trimmed = net.trim();
    !trimmed.is_empty() && !matches!(trimmed, "default" | "bridge" | "host" | "none")
}

fn is_private_slot_network_name(name: &str) -> bool {
    name.starts_with("kin-") && name.ends_with("-net") && name.len() > "kin--net".len()
}

/// Inspect and build a verified [`PendingRemoteNetwork`] from an inspected Docker network object.
fn build_verified_pending_network(
    vm_id: &str,
    expected_name: &str,
    net_info: &Value,
) -> ClusterResult<Option<PendingRemoteNetwork>> {
    let id = net_info
        .get("Id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ClusterError::new(
                409,
                "remote_network_identity_unverifiable",
                "远端网络检查缺少不可变网络 ID，拒绝清理",
            )
        })?;
    let name = net_info
        .get("Name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(expected_name);
    let owner_vm = net_info
        .pointer("/Labels/kin.egress.vm")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(ref owner) = owner_vm {
        if owner != vm_id {
            // P1-5 (N1): NEVER collapse a conflicting owner into `Ok(None)` — defer fail-closed!
            return Err(ClusterError::new(
                409,
                "remote_network_owner_mismatch",
                format!("远端网络 {name} 归属槽位 {owner} 与待清理槽位 {vm_id} 冲突，延迟清理"),
            ));
        }
        return Ok(Some(PendingRemoteNetwork {
            id: id.to_owned(),
            name: name.to_owned(),
            owner_vm_id: Some(owner.clone()),
            shared: false,
        }));
    }
    // Round 10 P1-3: Private `kin-<slot>-net` networks MUST carry an affirmative
    // `kin.egress.vm == vm_id` label; absent/blank labels fail closed BEFORE removing the main
    // container so network persistence & helper cleanup can never be skipped!
    if is_private_slot_network_name(name) || is_private_slot_network_name(expected_name) {
        return Err(ClusterError::new(
            409,
            "remote_network_owner_missing",
            format!("私有远端网络 {name} 缺少有效的 kin.egress.vm 归属标签，延迟清理"),
        ));
    }
    if name.starts_with("kin-eg-") {
        return Ok(Some(PendingRemoteNetwork {
            id: id.to_owned(),
            name: name.to_owned(),
            owner_vm_id: None,
            shared: true,
        }));
    }
    Ok(None)
}

/// Verify that a remote network release outcome is genuinely settled (`P1-4`):
/// - `released == true` -> removed;
/// - `absent == true` -> confirmed already absent;
/// - `reason == "in_use" && shared == true` -> intentional shared egress network serving other live slots.
///
/// Anything else (including `released: false, reason: "in_use"` on a per-slot/unshared network!)
/// fails closed so B4 stays pending and is NOT cleared.
fn ensure_remote_network_release_settled(res: &Value) -> ClusterResult<()> {
    if res.get("released").and_then(Value::as_bool) == Some(true) {
        return Ok(());
    }
    if res.get("absent").and_then(Value::as_bool) == Some(true) {
        return Ok(());
    }
    if res.get("reason").and_then(Value::as_str) == Some("in_use")
        && res.get("shared").and_then(Value::as_bool) == Some(true)
    {
        return Ok(());
    }
    Err(ClusterError::new(
        409,
        "remote_network_release_blocked",
        format!("远端网络尚未确认释放，保持 B4 待清理状态: {res}"),
    ))
}

/// Core B4 deferred-remote teardown state machine (`P1-3` + `P1-4`):
/// 1. Verifies container identity (if present) AND verifies the remote slot directory generation
///    marker under the shared `flock` **BEFORE** any destructive container or network mutation!
/// 2. If container is present and uses an owned network, inspects the network, verifies ownership,
///    and durably persists its immutable `PendingRemoteNetwork` (`id`, `name`, `owner_vm_id`,
///    `shared`) BEFORE removing the container.
/// 3. Removes the container strictly by immutable container ID, releases the network strictly by
///    immutable network ID while verifying the release outcome (never discarding blocked `in_use`),
///    and removes the remote directory under shared `flock` + generation marker.
/// 4. On retry when the container is already absent, STILL verifies the remote generation guard,
///    re-checks and releases any persisted `PendingRemoteNetwork` by immutable ID (rejecting
///    same-name/different-ID replacements and blocked releases), and removes the directory.
pub async fn destroy_deferred_remote_slot_with_backend<B: DeferredRemoteBackend>(
    backend: &B,
    vm_id: &str,
    expected_container_id: Option<&str>,
    expected_generation: Option<&str>,
    archived_at_ms: Option<i64>,
    persisted_pending_network: Option<&PendingRemoteNetwork>,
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
            // P1-2 / P1-3: Verify the remote directory generation marker under shared flock BEFORE
            // mutating any container or network! Strictly distinguish `Absent` from `Matched`:
            // NEVER treat an absent directory as a generation match when a live container exists
            // without a verified archived container ID!
            let dir_check = backend
                .verify_remote_slot_dir_generation(vm_id, dir_generation.as_deref())
                .await?;
            let has_archived_cid = expected_container_id
                .map(str::trim)
                .is_some_and(|s| !s.is_empty());
            if dir_check == RemoteDirGenerationCheck::Absent && !has_archived_cid {
                return Err(ClusterError::new(
                    409,
                    "remote_slot_live_container_dir_absent_unverifiable",
                    "远端容器仍存在但槽目录已消失且归档缺少容器 ID，无法确认世代归属，拒绝清理",
                ));
            }
            let net = i
                .pointer("/HostConfig/NetworkMode")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let verified_net = if is_reclaimable_remote_network(net) {
                match backend.inspect_network(net).await? {
                    Some(net_info) => build_verified_pending_network(vm_id, net, &net_info)?,
                    None => None,
                }
            } else {
                None
            };
            // P1-4: Durably persist the verified immutable network ID & ownership BEFORE removing
            // the container so a partial-failure retry removes strictly by immutable ID!
            if let Some(ref pnet) = verified_net {
                backend.persist_pending_network(pnet).await?;
            }
            // P1-3: Remove strictly by immutable inspected container ID (never reusable name!).
            backend.remove_container_by_id(live_cid).await?;
            if let Some(ref pnet) = verified_net {
                let rel = backend.release_remote_egress_verified(vm_id, pnet).await?;
                ensure_remote_network_release_settled(&rel)?;
            }
            backend
                .remove_remote_slot_dir_if_verified(vm_id, dir_generation.as_deref())
                .await?;
        } else {
            // P1-3: Verify generation guard BEFORE mutating any network on retry too!
            backend
                .verify_remote_slot_dir_generation(vm_id, dir_generation.as_deref())
                .await?;
            // Container already absent: release/confirm persisted pending network by immutable ID.
            if let Some(pnet) = persisted_pending_network {
                let rel = backend.release_remote_egress_verified(vm_id, pnet).await?;
                ensure_remote_network_release_settled(&rel)?;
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
    F: Fn(&PendingRemoteNetwork) -> Result<(), String> + Send + Sync,
{
    mgr: &'a Arc<ClusterManager>,
    session: &'a NodeSession,
    persist_net: F,
}

#[async_trait::async_trait]
impl<F> DeferredRemoteBackend for NodeSessionB4Backend<'_, F>
where
    F: Fn(&PendingRemoteNetwork) -> Result<(), String> + Send + Sync,
{
    async fn inspect_container(&self, name: &str) -> ClusterResult<Option<Value>> {
        inspect(self.session, name).await
    }
    async fn inspect_network(&self, id_or_name: &str) -> ClusterResult<Option<Value>> {
        self.session
            .docker
            .inspect_network(id_or_name)
            .await
            .map(|opt| opt.map(|v| crate::js::to_serde(&v)))
            .map_err(engine_err)
    }
    async fn verify_remote_slot_dir_generation(
        &self,
        vm_id: &str,
        expected_generation: Option<&str>,
    ) -> ClusterResult<RemoteDirGenerationCheck> {
        verify_remote_slot_dir_generation(self.session, vm_id, expected_generation).await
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
    async fn release_remote_egress_verified(
        &self,
        vm_id: &str,
        network: &PendingRemoteNetwork,
    ) -> ClusterResult<Value> {
        release_remote_egress_by_id(self.session, vm_id, network).await
    }
    async fn remove_remote_slot_dir_if_verified(
        &self,
        vm_id: &str,
        expected_generation: Option<&str>,
    ) -> ClusterResult<bool> {
        remove_remote_slot_dir_if_verified(self.session, vm_id, expected_generation).await
    }
    async fn persist_pending_network(&self, network: &PendingRemoteNetwork) -> ClusterResult<()> {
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
#[derive(Clone, Debug, Default)]
pub struct DeferredRemoteSpec<'a> {
    pub expected_container_id: Option<&'a str>,
    pub expected_generation: Option<&'a str>,
    pub archived_at_ms: Option<i64>,
    pub persisted_pending_network: Option<PendingRemoteNetwork>,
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
    F: Fn(&PendingRemoteNetwork) -> Result<(), String> + Send + Sync,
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
        spec.persisted_pending_network.as_ref(),
    )
    .await
}

/// `P1-3` + `P1-5 (N1)`: Release a verified remote egress network strictly by its immutable
/// network ID using any [`vm2_slot::docker_engine::Engine`], enforcing:
/// 1. For private networks, BOTH the persisted `owner_vm_id` AND the live network's
///    `Labels["kin.egress.vm"]` MUST equal the requested `vm_id` (deferring any cross-owner or
///    conflicting record fail-closed!).
/// 2. Any per-slot egress helper container MUST pass ownership label verification
///    (`kin.egress == "1"` and `kin.egress.vm == vm_id`) and is removed strictly by its verified
///    **immutable container ID** (never by reusable name!).
/// 3. Network deletion uses [`vm2_slot::docker_engine::Engine::remove_network_strict`] so HTTP
///    403 and 409 are NEVER silently mapped to `released: true`!
pub async fn release_remote_egress_by_id_with_engine<
    C: vm2_slot::docker_engine::DockerConnector,
>(
    docker: &vm2_slot::docker_engine::Engine<C>,
    vm_id: &str,
    net: &PendingRemoteNetwork,
) -> ClusterResult<Value> {
    if net.id.trim().is_empty() {
        return Err(ClusterError::new(
            409,
            "remote_network_identity_unverifiable",
            "远端网络缺少不可变网络 ID，拒绝按名称删除",
        ));
    }
    // P1-5 (N1): Persisted owner on a private network MUST match the requested `vm_id`!
    if let Some(ref exp_owner) = net.owner_vm_id
        && exp_owner != vm_id
    {
        return Err(ClusterError::new(
            409,
            "remote_network_owner_mismatch",
            format!("持久化远端网络归属槽位 {exp_owner} 与当前待清理槽位 {vm_id} 不一致，拒绝删除"),
        ));
    }
    if !net.shared && net.owner_vm_id.as_deref() != Some(vm_id) {
        return Err(ClusterError::new(
            409,
            "remote_network_owner_mismatch",
            format!("私有远端网络缺少匹配的归属槽位 {vm_id}，拒绝删除"),
        ));
    }
    let Some(info) = docker.inspect_network(&net.id).await.map_err(engine_err)? else {
        return Ok(json!({"released": false, "absent": true, "network_id": net.id}));
    };
    let info = crate::js::to_serde(&info);
    let live_id = info.get("Id").and_then(Value::as_str).unwrap_or("");
    let live_name = info.get("Name").and_then(Value::as_str).unwrap_or("");
    if live_id != net.id || (!net.name.is_empty() && live_name != net.name) {
        return Err(ClusterError::new(
            409,
            "remote_network_id_mismatch",
            "远端网络 ID/名称与持久化记录不匹配，疑似同名替换，拒绝删除",
        ));
    }
    let label_owner = info
        .pointer("/Labels/kin.egress.vm")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|x| !x.is_empty());
    // P1-5 (N1): Live owner label MUST match requested `vm_id` whenever present OR on any private
    // network!
    if let Some(actual_owner) = label_owner
        && actual_owner != vm_id
    {
        return Err(ClusterError::new(
            409,
            "remote_network_owner_mismatch",
            format!("远端网络归属槽标签 {actual_owner} 与当前待清理槽位 {vm_id} 不一致，拒绝删除"),
        ));
    }
    if !net.shared && label_owner != Some(vm_id) {
        return Err(ClusterError::new(
            409,
            "remote_network_owner_mismatch",
            format!("私有远端网络缺少归属槽标签 {vm_id}，拒绝删除"),
        ));
    }
    let owned = label_owner == Some(vm_id) || (net.shared && live_name.starts_with("kin-eg-"));
    if !owned {
        return Ok(json!({"released": false, "reason": "not_owned"}));
    }
    if let Some(containers) = info.get("Containers").and_then(Value::as_object)
        && !containers.is_empty()
    {
        let target_cname = container_name(vm_id);
        let self_still_attached = containers.values().any(|c| {
            c.get("Name")
                .and_then(Value::as_str)
                .map(|n| n.trim_start_matches('/'))
                == Some(target_cname.as_str())
        });
        let intentional_shared = net.shared && label_owner.is_none() && !self_still_attached;
        return Ok(json!({
            "released": false,
            "reason": "in_use",
            "shared": intentional_shared,
            "network_id": net.id,
        }));
    }
    // P1-5 (N1): Inspect the per-slot egress helper container's labels & immutable ID first, and
    // remove strictly by its verified immutable container ID (NEVER by reusable name!).
    if label_owner == Some(vm_id) {
        let helper = format!("{}-egress", container_name(vm_id));
        if let Some(hinfo) = docker
            .inspect_container(&helper)
            .await
            .map_err(engine_err)?
        {
            let hdoc = crate::js::to_serde(&hinfo);
            let helper_id = hdoc
                .get("Id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    ClusterError::new(
                        409,
                        "remote_helper_id_missing",
                        "远端出口辅助容器缺少不可变容器 ID，拒绝按名称删除",
                    )
                })?;
            let helper_vm = hdoc
                .pointer("/Config/Labels/kin.egress.vm")
                .and_then(Value::as_str)
                .map(str::trim);
            let helper_marker = hdoc
                .pointer("/Config/Labels/kin.egress")
                .and_then(Value::as_str)
                .map(str::trim);
            if helper_vm != Some(vm_id) || helper_marker != Some("1") {
                return Err(ClusterError::new(
                    409,
                    "remote_helper_owner_mismatch",
                    format!(
                        "远端出口辅助容器 {helper} 标签不匹配当前槽位 {vm_id}，疑似已被替换，拒绝删除"
                    ),
                ));
            }
            docker
                .remove_container(helper_id, true, true)
                .await
                .map_err(|e| {
                    if e.is_missing(Missing::Container) {
                        ClusterError::new(
                            409,
                            "remote_helper_replaced",
                            "远端出口辅助容器在删除时消失或已被替换",
                        )
                    } else {
                        engine_err(e)
                    }
                })?;
        }
    }
    // P1-3: Strictly distinguish 204/404 from 403/409 so B4 NEVER clears when Docker refuses DELETE!
    match docker
        .remove_network_strict(&net.id)
        .await
        .map_err(engine_err)?
    {
        vm2_slot::docker_engine::NetworkDeleteOutcome::Removed => Ok(json!({
            "released": true,
            "network": net.name,
            "network_id": net.id,
        })),
        vm2_slot::docker_engine::NetworkDeleteOutcome::NotFound => Ok(json!({
            "released": false,
            "absent": true,
            "network_id": net.id,
        })),
        vm2_slot::docker_engine::NetworkDeleteOutcome::InUseOrForbidden(status) => {
            // Re-inspect by immutable ID to distinguish a concurrent disappearance or an
            // intentional shared network from a blocked release (403/409 on private or forbidden).
            if status == 409 && net.shared && label_owner.is_none() {
                let recheck = docker.inspect_network(&net.id).await.map_err(engine_err)?;
                match recheck {
                    None => {
                        return Ok(json!({
                            "released": false,
                            "absent": true,
                            "network_id": net.id,
                        }));
                    }
                    Some(live) => {
                        let live_val = crate::js::to_serde(&live);
                        let target_cname = container_name(vm_id);
                        let self_attached = live_val
                            .get("Containers")
                            .and_then(Value::as_object)
                            .is_some_and(|cs| {
                                cs.values().any(|c| {
                                    c.get("Name")
                                        .and_then(Value::as_str)
                                        .map(|n| n.trim_start_matches('/'))
                                        == Some(target_cname.as_str())
                                })
                            });
                        let other_attached = live_val
                            .get("Containers")
                            .and_then(Value::as_object)
                            .is_some_and(|cs| !cs.is_empty());
                        if other_attached && !self_attached {
                            return Ok(json!({
                                "released": false,
                                "reason": "in_use",
                                "shared": true,
                                "network_id": net.id,
                            }));
                        }
                    }
                }
            }
            Ok(json!({
                "released": false,
                "reason": "in_use",
                "shared": false,
                "http_status": status,
                "network_id": net.id,
            }))
        }
    }
}

/// `P1-4`: Release a verified remote egress network strictly by its immutable network ID.
pub async fn release_remote_egress_by_id(
    s: &NodeSession,
    vm_id: &str,
    net: &PendingRemoteNetwork,
) -> ClusterResult<Value> {
    release_remote_egress_by_id_with_engine(&s.docker, vm_id, net).await
}

fn remove_slot_dir_script(dir: &str, vm_id: &str, generation: Option<&str>) -> String {
    let lock = remote_slot_lock_path(dir, vm_id);
    // An unversioned legacy slot may have a remotely minted marker. Retire the
    // empty generation under the same flock checked by both prepare scripts.
    let generation = generation.unwrap_or("").trim();
    let retired = shell_quote(&retired_generation_path(&lock, generation));
    format!(
        "set -eu; DIR={}; LOCK={}; GEN={}; MARKER=\"$DIR/{REMOTE_SLOT_GEN_FILE}\"; \
        mkdir -p \"$(dirname \"$LOCK\")\"; exec 9>\"$LOCK\"; flock -w 15 9; \
        if [ -n \"$GEN\" ] && [ -e \"$MARKER\" ] && [ \"$(cat \"$MARKER\")\" != \"$GEN\" ]; then echo MARKER_MISMATCH >&2; exit 1; fi; \
        if [ -d {retired} ]; then \
          if [ ! -e \"$DIR\" ]; then exit 0; fi; \
          echo MARKER_RETIRED >&2; exit 1; \
        fi; \
        mkdir {retired}; \
        if ! rm -rf \"$DIR\"; then rmdir {retired}; exit 1; fi",
        shell_quote(dir),
        shell_quote(&lock),
        shell_quote(generation)
    )
}

/// `removeRemoteSlotDir(vm, session)`.
async fn remove_remote_slot_dir(
    s: &NodeSession,
    vm_id: &str,
    generation: Option<&str>,
) -> ClusterResult<()> {
    let dir = remote_slot_dir(&s.host, vm_id);
    run_remote(
        &*s.conn.session,
        &remove_slot_dir_script(&dir, vm_id, generation),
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

    #[cfg(target_os = "linux")]
    #[test]
    fn legacy_delete_fences_queued_unversioned_prepare_before_g2() {
        let root = std::env::temp_dir().join(format!("slot-legacy-{}", std::process::id()));
        let slot = root.join("vm");
        let dir = slot.to_str().unwrap();
        let lock = remote_slot_lock_path(dir, "vm");
        let run = |script: &str| {
            std::process::Command::new("sh")
                .args(["-c", script])
                .output()
                .unwrap()
        };
        let legacy = crate::js::to_js(&json!({"id":"vm", "node_id":"node"}));
        let generation = crate::node_boot::vm_slot_generation(&legacy);
        assert!(generation.is_none());
        let queued = crate::node_files::prepare_remote_dir_script(dir, None, generation.as_deref());
        let remove = remove_slot_dir_script(dir, "vm", generation.as_deref());
        assert!(run(&queued).status.success());
        assert!(run(&remove).status.success());
        for script in [queued, build_prepare_remote_dir_script(dir, &lock, "")] {
            let result = run(&script);
            assert!(!result.status.success());
            assert!(String::from_utf8_lossy(&result.stderr).contains("MARKER_RETIRED"));
            assert!(!slot.exists());
        }
        assert!(
            run(&crate::node_files::prepare_remote_dir_script(
                dir,
                None,
                Some("G2")
            ))
            .status
            .success()
        );
        assert!(!run(&remove).status.success());
        assert_eq!(
            std::fs::read_to_string(slot.join(REMOTE_SLOT_GEN_FILE)).unwrap(),
            "G2\n"
        );
        assert!(
            run(&remove_slot_dir_script(dir, "vm", Some("G2")))
                .status
                .success()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stale_prepare_cannot_resurrect_retired_generation_in_recreation_gap() {
        let root = std::env::temp_dir().join(format!("slot-retire-{}", std::process::id()));
        let slot = root.join("vm");
        let dir = slot.to_str().unwrap();
        let lock = remote_slot_lock_path(dir, "vm");
        let run = |script: &str| {
            std::process::Command::new("sh")
                .args(["-c", script])
                .output()
                .unwrap()
        };
        let prepare =
            |generation| crate::node_files::prepare_remote_dir_script(dir, None, Some(generation));
        let stale = prepare("G1");
        assert!(run(&stale).status.success());
        assert!(
            run(&remove_slot_dir_script(dir, "vm", Some("G1")))
                .status
                .success()
        );
        assert!(!run(&stale).status.success());
        assert!(!slot.exists());
        let second = prepare("G2");
        assert!(run(&second).status.success());
        assert_eq!(
            std::fs::read_to_string(slot.join(REMOTE_SLOT_GEN_FILE)).unwrap(),
            "G2\n"
        );
        let cleanup = build_atomic_b4_dir_cleanup_script(dir, &lock, None, Some("G2"), None);
        assert!(run(&cleanup).status.success());
        assert!(!run(&stale).status.success());
        assert!(!run(&second).status.success());
        assert!(!slot.exists());
        assert!(run(&prepare("G3")).status.success());
        std::fs::remove_dir_all(root).unwrap();
    }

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
        // (b) `docker_sock_enoent`: `dial unix /var/run/docker.sock: connect: no such file or directory` -> MUST defer (P1-3)!
        // (c) `docker_ctx_not_found`: `context not found` -> MUST defer (P1-3)!
        // (d) `docker_absent`: unambiguous "Error: No such object: kin-vm-b4-r7" (exit 1) -> confirmed absent!
        let docker_err = tmp.join("fake-docker-err");
        let docker_sock_enoent = tmp.join("fake-docker-sock-enoent");
        let docker_ctx_not_found = tmp.join("fake-docker-ctx-not-found");
        let docker_prefix_2 = tmp.join("fake-docker-prefix-2");
        let docker_prefix_egress = tmp.join("fake-docker-prefix-egress");
        let docker_absent = tmp.join("fake-docker-absent");
        std::fs::write(
            &docker_err,
            "#!/bin/sh\necho 'Cannot connect to the Docker daemon at unix:///var/run/docker.sock' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::write(
            &docker_sock_enoent,
            "#!/bin/sh\necho 'dial unix /var/run/docker.sock: connect: no such file or directory' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::write(
            &docker_ctx_not_found,
            "#!/bin/sh\necho 'context not found' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::write(
            &docker_prefix_2,
            "#!/bin/sh\necho 'Error: No such object: kin-vm-b4-r72' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::write(
            &docker_prefix_egress,
            "#!/bin/sh\necho 'Error response from daemon: No such container: kin-vm-b4-r7-egress' >&2\nexit 1\n",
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
            for p in [
                &docker_err,
                &docker_sock_enoent,
                &docker_ctx_not_found,
                &docker_prefix_2,
                &docker_prefix_egress,
                &docker_absent,
            ] {
                std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }

        // 0. Real POSIX `sh -n` syntax validation on ALL generated remote_slot.rs shell scripts!
        for script in [
            build_prepare_remote_dir_script(slot_dir.to_str().unwrap(), &lock_path, "gen-1"),
            build_prepare_remote_dir_script(slot_dir.to_str().unwrap(), &lock_path, ""),
            build_verify_remote_dir_generation_script(
                slot_dir.to_str().unwrap(),
                &lock_path,
                Some("gen-1"),
            ),
            build_atomic_b4_dir_cleanup_script(
                slot_dir.to_str().unwrap(),
                &lock_path,
                Some("kin-vm-b4-r7"),
                Some("gen-1"),
                None,
            ),
            build_atomic_b4_dir_cleanup_script(
                slot_dir.to_str().unwrap(),
                &lock_path,
                None,
                Some("gen-1"),
                None,
            ),
        ] {
            let syn = std::process::Command::new("sh")
                .arg("-n")
                .arg("-c")
                .arg(&script)
                .output()
                .unwrap();
            assert!(
                syn.status.success(),
                "remote_slot.rs generated invalid POSIX sh: {}",
                String::from_utf8_lossy(&syn.stderr)
            );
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

        // 4. Failed Docker inspect — INCLUDING socket ENOENT, `context not found`, AND prefix-sharing
        // non-target container names (`kin-vm-b4-r72`, `kin-vm-b4-r7-egress`, P1-2) — MUST defer!
        for fake_docker in [
            &docker_err,
            &docker_sock_enoent,
            &docker_ctx_not_found,
            &docker_prefix_2,
            &docker_prefix_egress,
        ] {
            let script_docker_err = build_atomic_b4_dir_cleanup_script(
                slot_dir.to_str().unwrap(),
                &lock_path,
                Some("kin-vm-b4-r7"),
                Some("gen-creator-1"),
                Some(fake_docker.to_str().unwrap()),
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
                "remote_docker_inspect_failed",
                "fake docker {} must defer fail-closed",
                fake_docker.display()
            );
            assert!(
                slot_dir.exists(),
                "dir must NOT be deleted when docker inspect fails ({})",
                fake_docker.display()
            );
        }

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
            return_blocked_in_use: AtomicBool,
            generation_mismatch: AtomicBool,
            dir_absent: AtomicBool,
            live_network_id: SyncMutex<String>,
            persisted_network: SyncMutex<Option<PendingRemoteNetwork>>,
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
            async fn inspect_network(&self, id_or_name: &str) -> ClusterResult<Option<Value>> {
                let cur_id = self.live_network_id.lock().clone();
                if id_or_name == "kin-vm-b4-net" || id_or_name == cur_id {
                    Ok(Some(json!({
                        "Id": cur_id,
                        "Name": "kin-vm-b4-net",
                        "Labels": { "kin.egress.vm": "vm-b4-net-retry" }
                    })))
                } else {
                    Ok(None)
                }
            }
            async fn verify_remote_slot_dir_generation(
                &self,
                vm_id: &str,
                _expected_generation: Option<&str>,
            ) -> ClusterResult<RemoteDirGenerationCheck> {
                self.events.lock().push(format!("verify_gen:{vm_id}"));
                if self.generation_mismatch.load(Ordering::Acquire) {
                    return Err(ClusterError::new(
                        409,
                        "remote_dir_marker_mismatch",
                        "simulated mismatched generation",
                    ));
                }
                if self.dir_absent.load(Ordering::Acquire) {
                    return Ok(RemoteDirGenerationCheck::Absent);
                }
                Ok(RemoteDirGenerationCheck::Matched)
            }
            async fn remove_container_by_id(&self, live_cid: &str) -> ClusterResult<()> {
                self.events
                    .lock()
                    .push(format!("remove_container:{live_cid}"));
                self.container_present.store(false, Ordering::Release);
                Ok(())
            }
            async fn release_remote_egress_verified(
                &self,
                _vm_id: &str,
                network: &PendingRemoteNetwork,
            ) -> ClusterResult<Value> {
                self.events
                    .lock()
                    .push(format!("release_network:{}", network.id));
                let cur_id = self.live_network_id.lock().clone();
                // Simulate Docker inspect by immutable ID: a replacement network with a different
                // ID is NOT matched by the old immutable ID!
                if cur_id != network.id {
                    return Ok(json!({
                        "released": false,
                        "absent": true,
                        "network_id": network.id
                    }));
                }
                if self.return_blocked_in_use.load(Ordering::Acquire) {
                    return Ok(json!({
                        "released": false,
                        "reason": "in_use",
                        "shared": false,
                        "network_id": network.id
                    }));
                }
                if self.fail_network_release.load(Ordering::Acquire) {
                    return Err(ClusterError::new(
                        502,
                        "docker_network_remove_failed",
                        "simulated transient network removal error",
                    ));
                }
                self.events
                    .lock()
                    .push(format!("removed_network_by_id:{}", network.id));
                Ok(json!({ "released": true, "network": network.name, "network_id": network.id }))
            }
            async fn remove_remote_slot_dir_if_verified(
                &self,
                vm_id: &str,
                _expected_generation: Option<&str>,
            ) -> ClusterResult<bool> {
                self.events.lock().push(format!("remove_dir:{vm_id}"));
                Ok(true)
            }
            async fn persist_pending_network(
                &self,
                network: &PendingRemoteNetwork,
            ) -> ClusterResult<()> {
                self.events
                    .lock()
                    .push(format!("persist_network:{}:{}", network.id, network.name));
                *self.persisted_network.lock() = Some(network.clone());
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
            return_blocked_in_use: AtomicBool::new(false),
            generation_mismatch: AtomicBool::new(true),
            dir_absent: AtomicBool::new(false),
            live_network_id: SyncMutex::new("net-id-orig-111".into()),
            persisted_network: SyncMutex::new(None),
            events: SyncMutex::new(Vec::new()),
        };

        // Attempt 0 (P1-3): Mismatched remote directory generation MUST abort BEFORE removing
        // container or network!
        let r0 = destroy_deferred_remote_slot_with_backend(
            &backend,
            "vm-b4-net-retry",
            Some("ctr-b4-orig"),
            Some("gen-b4-1"),
            Some(arch_ms),
            None,
        )
        .await;
        assert_eq!(r0["ok"], json!(false));
        assert_eq!(r0["code"], json!("remote_dir_marker_mismatch"));
        assert!(
            backend.container_present.load(Ordering::Acquire),
            "P1-3: container must NOT be removed when generation verification fails"
        );
        assert_eq!(
            *backend.events.lock(),
            vec!["verify_gen:vm-b4-net-retry"],
            "P1-3: zero destructive actions allowed before generation verification"
        );

        // Attempt 0b (Round 9 P1-2): `ABSENT` directory + live container with NO archived
        // container ID MUST defer (`remote_slot_live_container_dir_absent_unverifiable`), NOT
        // treat `ABSENT` as a generation match and remove on timestamp alone!
        backend.generation_mismatch.store(false, Ordering::Release);
        backend.dir_absent.store(true, Ordering::Release);
        backend.events.lock().clear();
        let r0b = destroy_deferred_remote_slot_with_backend(
            &backend,
            "vm-b4-net-retry",
            None,
            Some("gen-b4-1"),
            Some(arch_ms),
            None,
        )
        .await;
        assert_eq!(r0b["ok"], json!(false));
        assert_eq!(
            r0b["code"],
            json!("remote_slot_live_container_dir_absent_unverifiable")
        );
        assert!(
            backend.container_present.load(Ordering::Acquire),
            "P1-2: live container with ABSENT dir and no archived container ID must NOT be removed"
        );
        backend.dir_absent.store(false, Ordering::Release);

        // Attempt 1: generation matches; immutable network ID persisted BEFORE container removal;
        // network removal fails!
        backend.events.lock().clear();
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
        let persisted = backend.persisted_network.lock().clone().unwrap();
        assert_eq!(persisted.id, "net-id-orig-111");
        assert_eq!(persisted.name, "kin-vm-b4-net");
        assert_eq!(persisted.owner_vm_id.as_deref(), Some("vm-b4-net-retry"));
        assert!(!persisted.shared);
        let ev1 = backend.events.lock().clone();
        let pos_gen = ev1
            .iter()
            .position(|e| e == "verify_gen:vm-b4-net-retry")
            .unwrap();
        let pos_persist = ev1
            .iter()
            .position(|e| e == "persist_network:net-id-orig-111:kin-vm-b4-net")
            .unwrap();
        let pos_rm_ctr = ev1
            .iter()
            .position(|e| e == "remove_container:ctr-b4-orig")
            .unwrap();
        assert!(
            pos_gen < pos_persist && pos_persist < pos_rm_ctr,
            "verify_gen < persist_network < remove_container required: {ev1:?}"
        );

        // Attempt 2a (P1-4): `released: false, reason: "in_use"` (non-shared) MUST keep B4 pending
        // (`ok: false`, `remote_network_release_blocked`), NEVER cleared!
        backend.events.lock().clear();
        backend.return_blocked_in_use.store(true, Ordering::Release);
        let r2a = destroy_deferred_remote_slot_with_backend(
            &backend,
            "vm-b4-net-retry",
            Some("ctr-b4-orig"),
            Some("gen-b4-1"),
            Some(arch_ms),
            Some(&persisted),
        )
        .await;
        assert_eq!(
            r2a["ok"],
            json!(false),
            "P1-4: blocked in_use release must NOT report ok or clear B4: {r2a:?}"
        );
        assert_eq!(r2a["code"], json!("remote_network_release_blocked"));
        backend
            .return_blocked_in_use
            .store(false, Ordering::Release);

        // Attempt 2b (P1-4): Same-name replacement network with DIFFERENT immutable ID
        // (`net-id-replacement-999`) MUST NOT be deleted on retry!
        backend.events.lock().clear();
        backend.fail_network_release.store(false, Ordering::Release);
        *backend.live_network_id.lock() = "net-id-replacement-999".into();
        let r2b = destroy_deferred_remote_slot_with_backend(
            &backend,
            "vm-b4-net-retry",
            Some("ctr-b4-orig"),
            Some("gen-b4-1"),
            Some(arch_ms),
            Some(&persisted),
        )
        .await;
        assert_eq!(r2b["ok"], json!(true));
        let ev2b = backend.events.lock().clone();
        assert!(
            !ev2b.iter().any(|e| e.starts_with("removed_network_by_id:")),
            "P1-4: same-name replacement network with different ID must NOT be deleted: {ev2b:?}"
        );

        // Attempt 3: Original network ID still present & now removable -> removes strictly by
        // immutable ID `net-id-orig-111`, cleans dir, confirms teardown!
        backend.events.lock().clear();
        *backend.live_network_id.lock() = "net-id-orig-111".into();
        let r3 = destroy_deferred_remote_slot_with_backend(
            &backend,
            "vm-b4-net-retry",
            Some("ctr-b4-orig"),
            Some("gen-b4-1"),
            Some(arch_ms),
            Some(&persisted),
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
                "verify_gen:vm-b4-net-retry",
                "release_network:net-id-orig-111",
                "removed_network_by_id:net-id-orig-111",
                "remove_dir:vm-b4-net-retry",
                "drop_relays:vm-b4-net-retry",
            ]
        );

        // Reject legacy name-only string pending_network without immutable ID!
        assert_eq!(
            PendingRemoteNetwork::from_json(&json!("kin-vm-b4-net"))
                .unwrap_err()
                .code,
            "remote_network_identity_unverifiable"
        );
    }

    #[tokio::test]
    async fn p1_3_and_p1_5_real_engine_strict_delete_403_409_cross_owner_and_immutable_helper_id() {
        use parking_lot::Mutex as SyncMutex;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;
        use vm2_slot::docker_engine::{Engine, UnixConnector};

        // 1. First-pass conflicting owner MUST defer (`remote_network_owner_mismatch`), NOT `Ok(None)`!
        let conflict_err = build_verified_pending_network(
            "slot-A",
            "kin-slot-b-net",
            &json!({
                "Id": "net-b-1",
                "Name": "kin-slot-b-net",
                "Labels": { "kin.egress.vm": "slot-B" }
            }),
        )
        .unwrap_err();
        assert_eq!(conflict_err.code, "remote_network_owner_mismatch");

        // 1b. Round 10 P1-3: Private `kin-slot-A-net` with absent OR blank `kin.egress.vm` label
        // MUST defer fail-closed BEFORE removing the main container (zero destructive calls)!
        for bad_labels in [json!({}), json!({ "kin.egress.vm": "   " })] {
            struct MissingLabelBackend {
                labels: Value,
                destructive_calls: SyncMutex<Vec<String>>,
            }
            #[async_trait::async_trait]
            impl DeferredRemoteBackend for MissingLabelBackend {
                async fn inspect_container(&self, _name: &str) -> ClusterResult<Option<Value>> {
                    Ok(Some(json!({
                        "Id": "ctr-slot-a-1",
                        "Created": "2026-01-01T11:00:00Z",
                        "HostConfig": { "NetworkMode": "kin-slot-A-net" }
                    })))
                }
                async fn inspect_network(&self, _id_or_name: &str) -> ClusterResult<Option<Value>> {
                    Ok(Some(json!({
                        "Id": "net-slot-a-missing-lbl",
                        "Name": "kin-slot-A-net",
                        "Labels": self.labels.clone(),
                    })))
                }
                async fn verify_remote_slot_dir_generation(
                    &self,
                    _vm_id: &str,
                    _expected_generation: Option<&str>,
                ) -> ClusterResult<RemoteDirGenerationCheck> {
                    Ok(RemoteDirGenerationCheck::Matched)
                }
                async fn remove_container_by_id(&self, cid: &str) -> ClusterResult<()> {
                    self.destructive_calls
                        .lock()
                        .push(format!("remove_container:{cid}"));
                    Ok(())
                }
                async fn release_remote_egress_verified(
                    &self,
                    _vm_id: &str,
                    net: &PendingRemoteNetwork,
                ) -> ClusterResult<Value> {
                    self.destructive_calls
                        .lock()
                        .push(format!("release_network:{}", net.id));
                    Ok(json!({"released": true}))
                }
                async fn remove_remote_slot_dir_if_verified(
                    &self,
                    vm_id: &str,
                    _expected_generation: Option<&str>,
                ) -> ClusterResult<bool> {
                    self.destructive_calls
                        .lock()
                        .push(format!("remove_dir:{vm_id}"));
                    Ok(true)
                }
                async fn persist_pending_network(
                    &self,
                    _network: &PendingRemoteNetwork,
                ) -> ClusterResult<()> {
                    Ok(())
                }
                fn drop_slot_relays(&self, vm_id: &str) {
                    self.destructive_calls
                        .lock()
                        .push(format!("drop_relays:{vm_id}"));
                }
            }
            let ml_backend = MissingLabelBackend {
                labels: bad_labels,
                destructive_calls: SyncMutex::new(Vec::new()),
            };
            let arch_ms = vm2_slot::lifecycle::parse_iso_ms("2026-01-01T12:00:00Z").unwrap();
            let res = destroy_deferred_remote_slot_with_backend(
                &ml_backend,
                "slot-A",
                Some("ctr-slot-a-1"),
                Some("gen-a-1"),
                Some(arch_ms),
                None,
            )
            .await;
            assert_eq!(res["ok"], json!(false));
            assert_eq!(res["code"], json!("remote_network_owner_missing"));
            assert!(
                ml_backend.destructive_calls.lock().is_empty(),
                "Round 10 P1-3: missing/blank label on kin-<slot>-net must defer with ZERO destructive calls: {:?}",
                *ml_backend.destructive_calls.lock()
            );
        }

        let sock = std::env::temp_dir().join(format!(
            "vm2-b4-real-eng-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();

        #[derive(Clone)]
        struct MockState {
            net_delete_status: u16,
            helper_owner: String,
            helper_id: String,
            delete_paths: Vec<String>,
        }
        let state = Arc::new(SyncMutex::new(MockState {
            net_delete_status: 409,
            helper_owner: "slot-A".into(),
            helper_id: "helper-immut-id-777".into(),
            delete_paths: Vec::new(),
        }));
        let state_srv = Arc::clone(&state);
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let st = Arc::clone(&state_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let parts: Vec<&str> = first.split_whitespace().collect();
                    let method = parts.first().copied().unwrap_or("");
                    let path = parts.get(1).copied().unwrap_or("");
                    let (status, body) = if method == "GET" && path == "/networks/net-a-1" {
                        (
                            200u16,
                            json!({
                                "Id": "net-a-1",
                                "Name": "kin-slot-a-net",
                                "Driver": "bridge",
                                "Labels": { "kin.egress.vm": "slot-A" },
                                "Containers": {}
                            })
                            .to_string(),
                        )
                    } else if method == "GET" && path == "/networks/net-b-1" {
                        (
                            200u16,
                            json!({
                                "Id": "net-b-1",
                                "Name": "kin-slot-b-net",
                                "Driver": "bridge",
                                "Labels": { "kin.egress.vm": "slot-B" },
                                "Containers": {}
                            })
                            .to_string(),
                        )
                    } else if method == "GET" && path.contains("/containers/kin-slot-A-egress/json")
                    {
                        let g = st.lock();
                        (
                            200u16,
                            json!({
                                "Id": g.helper_id,
                                "Config": {
                                    "Labels": {
                                        "kin.egress": "1",
                                        "kin.egress.vm": g.helper_owner,
                                    }
                                }
                            })
                            .to_string(),
                        )
                    } else if method == "DELETE" && path.starts_with("/containers/") {
                        st.lock().delete_paths.push(path.to_owned());
                        (204u16, String::new())
                    } else if method == "DELETE" && path.starts_with("/networks/") {
                        let mut g = st.lock();
                        g.delete_paths.push(path.to_owned());
                        let code = g.net_delete_status;
                        let body = if code == 204 {
                            String::new()
                        } else {
                            json!({ "message": format!("status-{code}") }).to_string()
                        };
                        (code, body)
                    } else {
                        (404u16, r#"{"message":"not found"}"#.to_owned())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                });
            }
        });

        let eng = Engine::new(UnixConnector::new(&sock), "");

        // 2. P1-5 (N1): Cross-owner retry — pending record for slot-A listing owner_vm_id="slot-B"
        // while live network also says "slot-B" MUST defer and send ZERO DELETEs!
        let cross_net = PendingRemoteNetwork {
            id: "net-b-1".into(),
            name: "kin-slot-b-net".into(),
            owner_vm_id: Some("slot-B".into()),
            shared: false,
        };
        let err_cross = release_remote_egress_by_id_with_engine(&eng, "slot-A", &cross_net)
            .await
            .unwrap_err();
        assert_eq!(err_cross.code, "remote_network_owner_mismatch");
        assert!(
            state.lock().delete_paths.is_empty(),
            "P1-5: cross-owner retry must not delete B's helper or network"
        );

        // 3. P1-5 (N1): Replaced helper container with mismatched owner ("slot-other") -> deferred,
        // ZERO DELETE calls sent!
        state.lock().helper_owner = "slot-other".into();
        let net_a = PendingRemoteNetwork {
            id: "net-a-1".into(),
            name: "kin-slot-a-net".into(),
            owner_vm_id: Some("slot-A".into()),
            shared: false,
        };
        let err_helper = release_remote_egress_by_id_with_engine(&eng, "slot-A", &net_a)
            .await
            .unwrap_err();
        assert_eq!(err_helper.code, "remote_helper_owner_mismatch");
        assert!(
            state.lock().delete_paths.is_empty(),
            "P1-5: mismatched helper must NOT be deleted"
        );

        // 4. P1-3: Real Engine HTTP 409 and HTTP 403 DELETE responses MUST NOT settle/clear B4!
        state.lock().helper_owner = "slot-A".into();
        for status in [409u16, 403u16] {
            state.lock().net_delete_status = status;
            state.lock().delete_paths.clear();
            let res = release_remote_egress_by_id_with_engine(&eng, "slot-A", &net_a)
                .await
                .unwrap();
            assert_eq!(res["released"], json!(false));
            assert_eq!(res["http_status"], json!(status));
            let settled_err = ensure_remote_network_release_settled(&res).unwrap_err();
            assert_eq!(
                settled_err.code, "remote_network_release_blocked",
                "P1-3: HTTP {status} DELETE must keep B4 pending"
            );
            let dels = state.lock().delete_paths.clone();
            assert!(
                dels.iter()
                    .any(|p| p.starts_with("/containers/helper-immut-id-777")),
                "P1-5: helper MUST be deleted by verified immutable ID, got {dels:?}"
            );
            assert!(
                !dels.iter().any(|p| p.contains("kin-slot-A-egress")),
                "P1-5: helper MUST NOT be deleted by reusable name, got {dels:?}"
            );
            assert!(
                dels.iter().any(|p| p == "/networks/net-a-1"),
                "P1-3: network MUST be deleted by immutable ID, got {dels:?}"
            );
        }

        // 5. P1-3: HTTP 404 DELETE confirms absence and settles cleanly!
        state.lock().net_delete_status = 404;
        state.lock().delete_paths.clear();
        let res_404 = release_remote_egress_by_id_with_engine(&eng, "slot-A", &net_a)
            .await
            .unwrap();
        assert_eq!(res_404["absent"], json!(true));
        ensure_remote_network_release_settled(&res_404).unwrap();

        srv.abort();
        let _ = std::fs::remove_file(&sock);
    }
}
