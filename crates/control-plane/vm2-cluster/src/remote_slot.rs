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

/// Pure fail-closed nanosecond directory identity/generation guard for B4 deferred remote cleanup
/// (`P1-3 / P1-C`) used on BOTH container-present and container-absent branches:
/// - `mtime_ns == None && ctime_ns == None`: directory already absent -> `Ok(false)`.
/// - If a directory container-id marker is present and `expected_container_id` is known and differs,
///   refuses with `409 remote_dir_marker_mismatch`.
/// - Requires `archived_at_ms == Some(arch_ms)` AND `max(mtime_ns, ctime_ns) <= arch_ms * 1_000_000`
///   (sub-second nanosecond precision so a same-second `T+900ms` replacement dir vs `T+100ms`
///   archive is ALWAYS refused with `409 remote_dir_modified_after_archive`!).
pub fn verify_remote_dir_identity_ns_for_archive(
    mtime_ns: Option<i128>,
    ctime_ns: Option<i128>,
    archived_at_ms: Option<i64>,
    dir_marker_cid: Option<&str>,
    expected_container_id: Option<&str>,
) -> ClusterResult<bool> {
    let dir_ts_ns = match (mtime_ns, ctime_ns) {
        (None, None) => return Ok(false),
        (Some(m), Some(c)) => m.max(c),
        (Some(m), None) => m,
        (None, Some(c)) => c,
    };
    if let (Some(actual), Some(expected)) = (
        dir_marker_cid.map(str::trim).filter(|s| !s.is_empty()),
        expected_container_id
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) && actual != expected
    {
        return Err(ClusterError::new(
            409,
            "remote_dir_marker_mismatch",
            "远端槽目录世代标记与归档容器 ID 不一致，疑似同名复用，拒绝清理",
        ));
    }
    let Some(arch_ms) = archived_at_ms else {
        return Err(ClusterError::new(
            409,
            "remote_dir_identity_unverifiable",
            "归档缺少精确时间戳，无法确认远端目录未被同名复用，延迟清理",
        ));
    };
    let arch_ns = i128::from(arch_ms).saturating_mul(1_000_000);
    if dir_ts_ns > arch_ns {
        return Err(ClusterError::new(
            409,
            "remote_dir_modified_after_archive",
            "远端槽目录修改/变更时间晚于归档时间，疑似同名复用，拒绝清理",
        ));
    }
    Ok(true)
}

/// Build ONE single atomic remote shell script (under a per-slot flock) that verifies sub-second
/// directory timestamps (`max(st_mtime_ns, st_ctime_ns)` across the slot dir & subdirs), optional
/// `.kin-slot-container-id` marker, and absence of a recreated live container BEFORE `rm -rf`.
pub fn build_atomic_b4_dir_cleanup_script(
    dir: &str,
    lock_path: &str,
    container_name: Option<&str>,
    expected_container_id: Option<&str>,
    archived_at_ms: Option<i64>,
) -> String {
    let Some(arch_ms) = archived_at_ms else {
        return "echo UNVERIFIABLE".to_owned();
    };
    let arch_ns = i128::from(arch_ms).saturating_mul(1_000_000);
    let d_q = shell_quote(dir);
    let l_q = shell_quote(lock_path);
    let exp_q = shell_quote(expected_container_id.unwrap_or(""));
    let cname_check = if let Some(cn) = container_name.filter(|s| !s.is_empty()) {
        format!(
            "if command -v docker >/dev/null 2>&1 && docker inspect {c} >/dev/null 2>&1; then echo CONTAINER_LIVE; exit 0; fi; ",
            c = shell_quote(cn)
        )
    } else {
        String::new()
    };
    format!(
        "set -eu; \
         LOCK={l_q}; DIR={d_q}; EXP_CID={exp_q}; ARCH_NS={arch_ns}; \
         if command -v flock >/dev/null 2>&1; then \
           exec 9>\"$LOCK\"; \
           flock -n 9 || {{ echo LOCKED; exit 0; }}; \
         fi; \
         if [ ! -e \"$DIR\" ]; then echo ABSENT; exit 0; fi; \
         {cname_check}\
         if [ -n \"$EXP_CID\" ] && [ -f \"$DIR/.kin-slot-container-id\" ]; then \
           ACT_CID=$(tr -d '\\r\\n' < \"$DIR/.kin-slot-container-id\" 2>/dev/null || true); \
           if [ -n \"$ACT_CID\" ] && [ \"$ACT_CID\" != \"$EXP_CID\" ]; then echo MARKER_MISMATCH; exit 0; fi; \
         fi; \
         TS_NS=\"\"; \
         if command -v python3 >/dev/null 2>&1; then \
           TS_NS=$(python3 -c 'import os,sys; d=sys.argv[1]; st=os.lstat(d); mx=max(st.st_mtime_ns, st.st_ctime_ns); \
             [mx:=max(mx, max(s.st_mtime_ns, s.st_ctime_ns)) for sub in (\"run\",\"cli-home\",\".kin-slot-container-id\") for p in [os.path.join(d,sub)] if os.path.exists(p) for s in [os.lstat(p)]]; \
             print(mx)' \"$DIR\" 2>/dev/null || true); \
         fi; \
         if [ -z \"$TS_NS\" ]; then \
           CAND=$(date -r \"$DIR\" +%s%N 2>/dev/null || true); \
           case \"$CAND\" in ''|*[!0-9]*) TS_NS=\"\" ;; *) if [ \"${{#CAND}}\" -ge 16 ]; then TS_NS=\"$CAND\"; fi ;; esac; \
         fi; \
         case \"$TS_NS\" in ''|*[!0-9]*) echo UNVERIFIABLE; exit 0 ;; esac; \
         if [ \"$TS_NS\" -gt \"$ARCH_NS\" ]; then echo MODIFIED_AFTER_ARCHIVE; exit 0; fi; \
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
        "MODIFIED_AFTER_ARCHIVE" => Err(ClusterError::new(
            409,
            "remote_dir_modified_after_archive",
            "远端槽目录修改/变更时间晚于归档时间，疑似同名复用，拒绝清理",
        )),
        "MARKER_MISMATCH" => Err(ClusterError::new(
            409,
            "remote_dir_marker_mismatch",
            "远端槽目录世代标记与归档容器 ID 不一致，疑似同名复用，拒绝清理",
        )),
        "CONTAINER_LIVE" => Err(ClusterError::new(
            409,
            "remote_slot_reused_generation_mismatch",
            "远端同名容器已重新出现，拒绝清理目录",
        )),
        "LOCKED" => Err(ClusterError::new(
            409,
            "remote_dir_cleanup_locked",
            "远端槽目录清理锁被占用，延迟清理",
        )),
        _ => Err(ClusterError::new(
            409,
            "remote_dir_identity_unverifiable",
            "无法以亚秒级精度确认远端槽目录世代，拒绝盲删，延迟清理",
        )),
    }
}

async fn remove_remote_slot_dir_if_verified(
    s: &NodeSession,
    vm_id: &str,
    expected_container_id: Option<&str>,
    archived_at_ms: Option<i64>,
) -> ClusterResult<bool> {
    if archived_at_ms.is_none() {
        return Err(ClusterError::new(
            409,
            "remote_dir_identity_unverifiable",
            "归档缺少时间戳，无法确认远端目录未被同名复用，延迟清理",
        ));
    }
    let dir = remote_slot_dir(&s.host, vm_id);
    let parent = std::path::Path::new(&dir)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "/tmp".to_owned());
    let lock_path = format!("{parent}/.kin-b4-{vm_id}.lock");
    let cname = container_name(vm_id);
    let script = build_atomic_b4_dir_cleanup_script(
        &dir,
        &lock_path,
        Some(&cname),
        expected_container_id,
        archived_at_ms,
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

/// Safe B4 deferred-remote cleanup (`P1-C` / `P1-3`):
/// - Inspects the remote container, verifies archived generation/identity (`verify_deferred_remote_identity`),
///   and removes by IMMUTABLE inspected container ID (`live_cid`), NEVER by reusable container name!
/// - On BOTH container-present and container-absent branches, verifies remote directory identity &
///   sub-second nanosecond mtime/ctime atomically under a per-slot remote flock BEFORE `rm -rf`,
///   deferring fail-closed whenever identity cannot be unambiguously verified!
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
            // P1-3 (Round 6): Verify directory identity/sub-second mtime atomically on the
            // container-present branch too (NEVER blindly `rm -rf` a reusable path!).
            remove_remote_slot_dir_if_verified(&s, vm_id, Some(live_cid), archived_at_ms).await?;
        } else {
            // Container already absent: verify & remove remote slot dir atomically in ONE locked
            // remote script execution with nanosecond precision!
            remove_remote_slot_dir_if_verified(
                &s,
                vm_id,
                expected_container_id,
                archived_at_ms,
            )
            .await?;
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

        // P1-3 (Round 6): Sub-second nanosecond comparison catches SAME-SECOND replacement
        // (`T+100ms` archive vs `T+900ms` replacement directory in the exact same Unix second!).
        let base_sec = arch_ms / 1000;
        let arch_t100_ms = base_sec * 1000 + 100;
        let dir_t900_ns = i128::from(base_sec * 1000 + 900) * 1_000_000;
        let dir_t050_ns = i128::from(base_sec * 1000 + 50) * 1_000_000;
        assert!(!verify_remote_dir_identity_ns_for_archive(None, None, None, None, None).unwrap());
        assert!(
            verify_remote_dir_identity_ns_for_archive(
                Some(dir_t050_ns),
                Some(dir_t050_ns),
                Some(arch_t100_ms),
                Some("ctr-old-1"),
                Some("ctr-old-1"),
            )
            .unwrap()
        );
        let err_same_sec = verify_remote_dir_identity_ns_for_archive(
            Some(dir_t900_ns),
            Some(dir_t900_ns),
            Some(arch_t100_ms),
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(err_same_sec.code, "remote_dir_modified_after_archive");

        // Container-present branch directory marker mismatch MUST also defer (409)!
        let err_marker = verify_remote_dir_identity_ns_for_archive(
            Some(dir_t050_ns),
            Some(dir_t050_ns),
            Some(arch_t100_ms),
            Some("ctr-reused-2"),
            Some("ctr-old-1"),
        )
        .unwrap_err();
        assert_eq!(err_marker.code, "remote_dir_marker_mismatch");

        let err_unver =
            verify_remote_dir_identity_ns_for_archive(Some(dir_t050_ns), None, None, None, None)
                .unwrap_err();
        assert_eq!(err_unver.code, "remote_dir_identity_unverifiable");

        // Real atomic shell script execution test on local filesystem:
        // 1. Replacement dir created AFTER archive timestamp (even within the same second!) -> refused, dir preserved.
        let tmp = std::env::temp_dir().join(format!(
            "vm2-b4-script-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let slot_dir = tmp.join("vm-b4-1");
        let lock_file = tmp.join(".kin-b4-vm-b4-1.lock");
        std::fs::create_dir_all(&slot_dir).unwrap();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        // Archive timestamp 200ms earlier than dir creation (typically same or prior second) -> refused!
        let script_newer = build_atomic_b4_dir_cleanup_script(
            slot_dir.to_str().unwrap(),
            lock_file.to_str().unwrap(),
            None,
            Some("ctr-old-1"),
            Some(now_ms - 200),
        );
        let out_newer = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script_newer)
            .output()
            .unwrap();
        let res_newer =
            parse_atomic_b4_dir_cleanup_outcome(&String::from_utf8_lossy(&out_newer.stdout));
        assert_eq!(
            res_newer.unwrap_err().code,
            "remote_dir_modified_after_archive"
        );
        assert!(
            slot_dir.exists(),
            "newer replacement dir must NOT be deleted"
        );

        // 2. Marker mismatch on container-present branch -> refused, dir preserved.
        std::fs::write(slot_dir.join(".kin-slot-container-id"), "ctr-reused-new\n").unwrap();
        let script_mismatch = build_atomic_b4_dir_cleanup_script(
            slot_dir.to_str().unwrap(),
            lock_file.to_str().unwrap(),
            None,
            Some("ctr-old-1"),
            Some(now_ms + 60_000),
        );
        let out_mm = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script_mismatch)
            .output()
            .unwrap();
        let res_mm = parse_atomic_b4_dir_cleanup_outcome(&String::from_utf8_lossy(&out_mm.stdout));
        assert_eq!(res_mm.unwrap_err().code, "remote_dir_marker_mismatch");
        assert!(
            slot_dir.exists(),
            "mismatched marker dir must NOT be deleted"
        );

        // 3. Matching marker + archive time strictly after dir mtime/ctime -> atomically removed!
        std::fs::write(slot_dir.join(".kin-slot-container-id"), "ctr-old-1\n").unwrap();
        let script_ok = build_atomic_b4_dir_cleanup_script(
            slot_dir.to_str().unwrap(),
            lock_file.to_str().unwrap(),
            None,
            Some("ctr-old-1"),
            Some(now_ms + 60_000),
        );
        let out_ok = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script_ok)
            .output()
            .unwrap();
        assert!(
            parse_atomic_b4_dir_cleanup_outcome(&String::from_utf8_lossy(&out_ok.stdout)).unwrap(),
            "matching verified dir must be removed atomically"
        );
        assert!(!slot_dir.exists(), "verified dir must be removed");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
