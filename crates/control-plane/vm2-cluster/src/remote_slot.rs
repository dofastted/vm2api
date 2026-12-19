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

/// Pure fail-closed directory mtime guard for B4 deferred remote cleanup when the remote
/// container is already absent (`P1-3 / P1-C`):
/// - `mtime_sec == None`: directory already absent -> safe (`Ok(false)` = nothing to delete).
/// - `mtime_sec == Some(sec)`: requires `archived_at_ms == Some(arch_ms)` AND `sec * 1000 <= arch_ms`;
///   if `archived_at_ms` is missing or the directory was modified AFTER archiving, refuses with 409
///   so a newly-reused remote slot directory is never blindly deleted!
pub fn verify_remote_dir_mtime_for_archive(
    mtime_sec: Option<i64>,
    archived_at_ms: Option<i64>,
) -> ClusterResult<bool> {
    let Some(sec) = mtime_sec else {
        return Ok(false);
    };
    let Some(arch_ms) = archived_at_ms else {
        return Err(ClusterError::new(
            409,
            "remote_dir_identity_unverifiable",
            "远端容器已不存在且归档缺少时间戳，无法确认远端目录未被同名复用，延迟清理",
        ));
    };
    if sec.saturating_mul(1000) > arch_ms {
        return Err(ClusterError::new(
            409,
            "remote_dir_modified_after_archive",
            "远端槽目录修改时间晚于归档时间，疑似同名复用，拒绝清理",
        ));
    }
    Ok(true)
}

/// Safe B4 deferred-remote cleanup (`P1-C` / `P1-3`):
/// - Inspects the remote container, verifies archived generation/identity (`verify_deferred_remote_identity`),
///   and removes by IMMUTABLE inspected container ID (`live_cid`), NEVER by reusable container name!
/// - When no container exists, verifies remote directory mtime against `archived_at_ms` via
///   [`verify_remote_dir_mtime_for_archive`] and defers unverifiable directory cleanup!
pub async fn destroy_deferred_remote_slot(
    mgr: &Arc<ClusterManager>,
    vm_id: &str,
    node_id: &str,
    expected_container_id: Option<&str>,
    archived_at_ms: Option<i64>,
) -> Value {
    let r: ClusterResult<Value> = async {
        let s = NodeSession::open(mgr, node_id).await?;
        let name = container_name(vm_id);
        let info = inspect(&s, &name).await?;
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
            // P1-3: Remove strictly by immutable inspected container ID (never reusable name!).
            s.docker
                .remove_container(live_cid, true, true)
                .await
                .map_err(|e| {
                    if e.is_missing(Missing::Container) {
                        ClusterError::new(
                            409,
                            "vm_teardown_unconfirmed",
                            "容器在删除时消失或已被替换",
                        )
                    } else {
                        engine_err(e)
                    }
                })?;
            let net = i
                .pointer("/HostConfig/NetworkMode")
                .and_then(Value::as_str)
                .unwrap_or("");
            release_remote_egress(&s, net).await?;
            remove_remote_slot_dir(&s, vm_id).await?;
        } else {
            // Container already absent: probe remote slot directory mtime before deleting so an
            // unverifiable or post-archive reused directory is deferred rather than blindly wiped!
            let dir = remote_slot_dir(&s.host, vm_id);
            let probe_cmd = format!(
                "if [ ! -e {d} ]; then echo ABSENT; else stat -c %Y {d} 2>/dev/null || echo UNKNOWN; fi",
                d = shell_quote(&dir)
            );
            let out = run_remote(
                &*s.conn.session,
                &probe_cmd,
                Some(Duration::from_millis(15_000)),
                None,
            )
            .await?;
            let trimmed = out.trim();
            let mtime_sec = if trimmed == "ABSENT" {
                None
            } else {
                let parsed = trimmed.parse::<i64>().ok();
                if parsed.is_none() {
                    return Err(ClusterError::new(
                        409,
                        "remote_dir_identity_unverifiable",
                        "无法读取远端槽目录修改时间，拒绝盲删，延迟清理",
                    ));
                }
                parsed
            };
            if verify_remote_dir_mtime_for_archive(mtime_sec, archived_at_ms)? {
                remove_remote_slot_dir(&s, vm_id).await?;
            }
        }
        mgr.drop_slot_relays(vm_id);
        Ok(json!({"ok": true, "action": if info.is_some() { "removed" } else { "absent" }, "teardownConfirmed": true}))
    }
    .await;
    r.unwrap_or_else(|e| failure(&e))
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
pub async fn prepare_remote_dir(s: &NodeSession, vm_id: &str) -> ClusterResult<String> {
    let dir = remote_slot_dir(&s.host, vm_id);
    let script = format!(
        "umask 077 && mkdir -p {d} {d}/run {d}/cli-home && chmod 700 {d}",
        d = shell_quote(&dir)
    );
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

        // P1-3: Missing container with unverifiable or post-archive remote dir mtime MUST defer
        // (refuse 409) instead of blindly deleting a potentially reused directory!
        let arch_sec = arch_ms / 1000;
        assert!(!verify_remote_dir_mtime_for_archive(None, None).unwrap());
        assert!(verify_remote_dir_mtime_for_archive(Some(arch_sec - 60), Some(arch_ms)).unwrap());
        let err_unver = verify_remote_dir_mtime_for_archive(Some(arch_sec - 60), None).unwrap_err();
        assert_eq!(err_unver.code, "remote_dir_identity_unverifiable");
        let err_newer =
            verify_remote_dir_mtime_for_archive(Some(arch_sec + 60), Some(arch_ms)).unwrap_err();
        assert_eq!(err_newer.code, "remote_dir_modified_after_archive");
    }
}
