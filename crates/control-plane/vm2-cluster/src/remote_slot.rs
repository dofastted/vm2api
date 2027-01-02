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

pub async fn inspect(s: &NodeSession, name: &str) -> ClusterResult<Option<Value>> {
    let doc = s.docker.inspect_container(name).await.map_err(engine_err)?;
    Ok(doc.map(|d| crate::js::to_serde(&d)))
}

pub fn failure(e: &ClusterError) -> Value {
    json!({"ok": false, "code": e.code, "error": e.message})
}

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
        // Controller-confirmed stop makes the old CRAG seat eligible for reclaim.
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

pub const REMOTE_SLOT_GEN_FILE: &str = ".kin-slot-gen";

pub fn remote_slot_lock_path(dir: &str, vm_id: &str) -> String {
    let parent = std::path::Path::new(dir)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "/tmp".to_owned());
    format!("{parent}/.kin-slot-{vm_id}.lock")
}

// Keep the retirement fence outside the deleted tree; queued SSH commands may arrive on a fresh connection.
pub(crate) fn retired_generation_path(lock: &str, generation: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(generation.trim().as_bytes());
    format!("{lock}.retired-{digest:x}")
}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteDirGenerationCheck {
    Matched,
    Absent,
}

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

    /// Rejects legacy name-only strings lacking an immutable network ID so replacement networks are never deleted.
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
    // Private `kin-<slot>-net` networks require an affirmative `kin.egress.vm` label; fail closed before container removal.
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
            // Verify remote dir generation under flock before mutation; never treat Absent as Matched without archived container ID.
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
            // Persist verified immutable network ID before removing the container so partial-failure retries remove by ID.
            if let Some(ref pnet) = verified_net {
                backend.persist_pending_network(pnet).await?;
            }
            backend.remove_container_by_id(live_cid).await?;
            if let Some(ref pnet) = verified_net {
                let rel = backend.release_remote_egress_verified(vm_id, pnet).await?;
                ensure_remote_network_release_settled(&rel)?;
            }
            backend
                .remove_remote_slot_dir_if_verified(vm_id, dir_generation.as_deref())
                .await?;
        } else {
            backend
                .verify_remote_slot_dir_generation(vm_id, dir_generation.as_deref())
                .await?;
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

#[derive(Clone, Debug, Default)]
pub struct DeferredRemoteSpec<'a> {
    pub expected_container_id: Option<&'a str>,
    pub expected_generation: Option<&'a str>,
    pub archived_at_ms: Option<i64>,
    pub persisted_pending_network: Option<PendingRemoteNetwork>,
}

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
    // Distinguish 204/404 from 403/409 so deferred cleanup never clears when Docker refuses DELETE.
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

pub async fn release_remote_egress_by_id(
    s: &NodeSession,
    vm_id: &str,
    net: &PendingRemoteNetwork,
) -> ClusterResult<Value> {
    release_remote_egress_by_id_with_engine(&s.docker, vm_id, net).await
}

fn remove_slot_dir_script(dir: &str, vm_id: &str, generation: Option<&str>) -> String {
    let lock = remote_slot_lock_path(dir, vm_id);
    // Legacy slots may have a remotely minted marker; retire empty generation under the shared flock.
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
mod p1_c_tests;
