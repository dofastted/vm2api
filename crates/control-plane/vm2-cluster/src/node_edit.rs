//! Node edit (`cluster/node-edit.mjs` + `cluster-manager.mjs:710-875` `_prepareEdit` /
//! `_assertEditCurrent` / `_probeEdit` / `probeUpdate` / `update`): edits keep the node's
//! placement identity. A connection edit authenticates a candidate connection first, checks
//! that every existing slot container still belongs to the node under the new login, then
//! swaps the candidate into the existing link object (relay closures keep working).
//!
//! The pure parts here are golden-tested (`node_edit.json`); the manager methods use them.

use serde_json::{Map, Value, json};

use crate::error::{ClusterError, ClusterResult};
use crate::node_host::NodeHost;
use crate::repo::{NodeRecord, NodeSecrets};
use crate::ssh::agent_ref::{assert_no_raw_key_fields, key_rebind_required, parse_agent_ref};
use crate::ssh::session::{SshSession, exec_collect, shell_quote};

pub const EDIT_FIELDS: [&str; 8] = [
    "label",
    "host",
    "port",
    "username",
    "auth_type",
    "password",
    "ssh_key_id",
    "expected_updated_at",
];

/// `nodeEditConflict()`.
pub fn node_edit_conflict() -> ClusterError {
    ClusterError::new(
        409,
        "node_edit_conflict",
        "节点配置或连接已变化，请刷新后重试",
    )
}

/// `assertNodeEditable(nodeId)`'s verdict (server.mjs:1895): `slot_busy` = any slot on the node
/// has requests in flight (or the scheduler snapshot is stale) or its slot lock is held;
/// `image_build_running` = `SlotImageJobs::build_running(node_id)`. vm2d's
/// `ManagerHooks::assert_node_editable` gathers the two and calls this.
pub fn assert_node_editable(slot_busy: bool, image_build_running: bool) -> ClusterResult<()> {
    if slot_busy || image_build_running {
        return Err(ClusterError::new(
            409,
            "node_in_use",
            "节点仍有进行中的请求、虚拟机操作或镜像构建，请完成后重试",
        ));
    }
    Ok(())
}

fn bad(msg: &str) -> ClusterError {
    ClusterError::new(400, "invalid_node_patch", msg)
}

/// `validateNodeEditPatch(node, patch)`.
pub fn validate_node_edit_patch(node: &Value, patch: &Value) -> ClusterResult<()> {
    let Some(p) = patch.as_object() else {
        return Err(bad("节点更新包含不支持的字段"));
    };
    assert_no_raw_key_fields(patch)?;
    if p.keys().any(|k| !EDIT_FIELDS.contains(&k.as_str())) {
        return Err(bad("节点更新包含不支持的字段"));
    }
    match p.get("expected_updated_at") {
        Some(Value::String(s)) if !s.is_empty() => {
            if node.get("updated_at") != Some(&Value::String(s.clone())) {
                return Err(node_edit_conflict());
            }
        }
        _ => return Err(bad("缺少节点配置版本，请刷新后重试")),
    }
    for k in EDIT_FIELDS {
        if k == "port" {
            continue;
        }
        if let Some(v) = p.get(k) {
            if !v.is_string() {
                return Err(bad("节点更新字段类型不合法"));
            }
        }
    }
    if let Some(port) = p.get("port") {
        if !port.is_number() && !port.is_string() {
            return Err(ClusterError::new(400, "invalid_port", "端口不合法"));
        }
    }
    Ok(())
}

/// `mergeNodeEdit(node, secrets, patch)` → join-form shaped input (`ssh_key_id`, never raw key
/// material) for `parseNodeInput`. Omitting `ssh_key_id` retains a valid saved `agent:<id>`
/// reference; an explicit empty `ssh_key_id` is rejected with `missing_ssh_key_id`, and a saved
/// legacy non-agent key cannot be retained until rebound (`ssh_key_rebind_required`).
pub fn merge_node_edit(node: &Value, secrets: &NodeSecrets, patch: &Value) -> ClusterResult<Value> {
    validate_node_edit_patch(node, patch)?;
    let p = patch.as_object().cloned().unwrap_or_default();
    let mut next: Map<String, Value> = node.as_object().cloned().unwrap_or_default();
    next.remove("password");
    next.remove("private_key");
    next.remove("passphrase");
    for (k, v) in &p {
        next.insert(k.clone(), v.clone());
    }
    let auth = next
        .get("auth_type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if auth != "password" && auth != "key" {
        return Err(ClusterError::new(
            400,
            "invalid_auth_type",
            "认证方式不合法",
        ));
    }
    let node_auth = node.get("auth_type").and_then(Value::as_str).unwrap_or("");
    let has = |k: &str| p.contains_key(k);
    let ps = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("");
    next.insert("password".into(), Value::Null);
    next.insert("ssh_key_id".into(), Value::Null);
    if auth == "password" {
        if has("ssh_key_id") {
            return Err(bad("密码认证不能提交密钥字段"));
        }
        if node_auth != "password" && ps("password").is_empty() {
            return Err(ClusterError::new(
                400,
                "missing_password",
                "切换认证方式时请填写新密码",
            ));
        }
        let pw = if has("password") {
            Some(ps("password").to_owned())
        } else {
            secrets.password.clone()
        };
        next.insert(
            "password".into(),
            pw.map(Value::String).unwrap_or(Value::Null),
        );
    } else {
        if has("password") {
            return Err(bad("私钥认证不能提交密码字段"));
        }
        if has("ssh_key_id") {
            let submitted = ps("ssh_key_id");
            if crate::ssh::text::js_trim(submitted).is_empty() {
                return Err(ClusterError::new(
                    400,
                    "missing_ssh_key_id",
                    "请填写 SSH 密钥 ID",
                ));
            }
            next.insert("ssh_key_id".into(), Value::String(submitted.to_owned()));
        } else if node_auth != "key" {
            return Err(ClusterError::new(
                400,
                "missing_ssh_key_id",
                "切换认证方式时请填写 SSH 密钥 ID",
            ));
        } else {
            let saved = secrets
                .private_key
                .as_deref()
                .and_then(parse_agent_ref)
                .ok_or_else(key_rebind_required)?;
            next.insert("ssh_key_id".into(), Value::String(saved.to_owned()));
        }
    }
    Ok(Value::Object(next))
}

/// `labelOnly` edit: every key is `label` or `expected_updated_at`.
pub fn is_label_only(patch: &Value) -> bool {
    patch
        .as_object()
        .is_some_and(|p| p.keys().all(|k| k == "label" || k == "expected_updated_at"))
}

/// The label of a label-only edit (`input.label.trim() || node.host`, max 64).
pub fn edit_label(node: &NodeRecord, patch: &Value) -> ClusterResult<String> {
    let label = match patch.get("label").and_then(Value::as_str) {
        Some(l) => {
            let t = crate::ssh::text::js_trim(l);
            if t.is_empty() {
                node.host()
            } else {
                t.to_string()
            }
        }
        None => node
            .0
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    };
    if crate::ssh::text::js_len(&label) > 64 {
        return Err(ClusterError::new(400, "invalid_label", "备注过长"));
    }
    Ok(label)
}

/// `nodePlacementVersion(vms)`: `JSON.stringify` of `{ id, runtime, runtime_type }` sorted by id.
pub fn node_placement_version(vms: &[Value]) -> String {
    let mut rows: Vec<Value> = vms
        .iter()
        .map(|vm| {
            json!({
                "id": vm.get("id").cloned().unwrap_or(Value::Null),
                "runtime": vm.get("runtime").filter(|v| truthy(v)).cloned().unwrap_or(Value::Null),
                "runtime_type": vm.get("runtime_type").filter(|v| truthy(v)).cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    // String.prototype.localeCompare on ids (ASCII slot ids: byte order is the same).
    rows.sort_by(|a, b| {
        a["id"]
            .as_str()
            .unwrap_or("")
            .cmp(b["id"].as_str().unwrap_or(""))
    });
    serde_json::to_string(&rows).unwrap_or_default()
}

fn truthy(v: &Value) -> bool {
    !matches!(v, Value::Null | Value::Bool(false))
        && v.as_str() != Some("")
        && v.as_f64() != Some(0.0)
}

/// `runtimeMismatch()`.
pub fn runtime_mismatch() -> ClusterError {
    ClusterError::new(
        409,
        "node_runtime_mismatch",
        "新连接无法确认现有虚拟机的用户、目录和容器，请保留原配置",
    )
}

/// `mountMatches(info, source, destination)`.
pub fn mount_matches(info: &Value, source: &str, destination: &str) -> bool {
    if let Some(m) = info.get("Mounts").and_then(Value::as_array) {
        return m.iter().any(|m| {
            m.get("Type").and_then(Value::as_str) == Some("bind")
                && m.get("Source").and_then(Value::as_str) == Some(source)
                && m.get("Destination").and_then(Value::as_str) == Some(destination)
        });
    }
    let exact = format!("{source}:{destination}");
    let prefix = format!("{source}:{destination}:");
    info.pointer("/HostConfig/Binds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|b| b == exact || b.starts_with(&prefix))
}

/// What `verifyNodeRuntimes` checks against one container (`None` = no container yet).
pub fn verify_runtime_container(
    host: &NodeHost,
    vm: &Value,
    info: Option<&Value>,
    slot_home: &str,
) -> ClusterResult<()> {
    let runtime = vm.get("runtime").cloned().unwrap_or(json!({}));
    let rs = |k: &str| {
        runtime
            .get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let Some(info) = info else {
        return Err(runtime_mismatch());
    };
    let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
    let label = |k: &str| {
        info.pointer("/Config/Labels")
            .and_then(|l| l.get(k))
            .and_then(Value::as_str)
    };
    if rs("container_id").is_some_and(|c| info.get("Id").and_then(Value::as_str) != Some(c))
        || label("kin.vm.id") != Some(id)
        || label("vm2api.cluster") != Some("1")
    {
        return Err(runtime_mismatch());
    }
    if host.uid != 0 && rs("user") != Some(format!("{}:{}", host.uid, host.gid).as_str()) {
        return Err(runtime_mismatch());
    }
    let kvm = rs("type").or_else(|| vm.get("runtime_type").and_then(Value::as_str)) == Some("kvm");
    let dir = format!("{}/vms/{id}", host.root);
    if !mount_matches(
        info,
        &format!("{dir}/run"),
        if kvm { "/slot/run" } else { "/run/kin" },
    ) || !mount_matches(
        info,
        &format!("{dir}/cli-home"),
        if kvm { "/slot/home" } else { slot_home },
    ) {
        return Err(runtime_mismatch());
    }
    Ok(())
}

/// `verifyNodeRuntimes(client, host, vms, previousHost)` (Linux nodes; macOS nodes are not
/// supported, S10-05). `inspect` = `inspectContainerOrNull` on the candidate connection.
pub async fn verify_node_runtimes<F, Fut>(
    s: &dyn SshSession,
    host: &NodeHost,
    vms: &[Value],
    previous: Option<&NodeHost>,
    slot_home: impl Fn(&Value) -> String,
    inspect: F,
) -> ClusterResult<()>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = ClusterResult<Option<Value>>>,
{
    if let Some(p) = previous {
        if p.root != host.root
            || p.uid != host.uid
            || p.gid != host.gid
            || p.platform != host.platform
        {
            return Err(runtime_mismatch());
        }
    }
    for vm in vms {
        let runtime = vm.get("runtime").cloned().unwrap_or(json!({}));
        let container = runtime
            .get("container_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                runtime
                    .get("container")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            });
        // A never-started empty slot has no node-side runtime to verify.
        let Some(container) = container else { continue };
        let info = inspect(container.to_string()).await?;
        verify_runtime_container(host, vm, info.as_ref(), &slot_home(vm))?;
        let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
        let dir = format!("{}/vms/{id}", host.root);
        let r = exec_collect(
            s,
            &format!(
                "test -d {} && test -d {}",
                shell_quote(&format!("{dir}/run")),
                shell_quote(&format!("{dir}/cli-home"))
            ),
            std::time::Duration::from_millis(10_000),
            1 << 20,
        )
        .await?;
        if r.code != Some(0) {
            return Err(runtime_mismatch());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_node() -> Value {
        json!({
            "id": "node-1",
            "label": "Node 1",
            "host": "10.0.0.1",
            "port": 22,
            "username": "root",
            "auth_type": "key",
            "jump_node_id": null,
            "updated_at": "2026-01-01T00:00:00.000Z"
        })
    }

    fn key_secrets(pk: Option<&str>) -> NodeSecrets {
        NodeSecrets {
            password: None,
            private_key: pk.map(str::to_owned),
            passphrase: None,
        }
    }

    #[test]
    fn merge_node_edit_enforces_ssh_agent_ref_and_rejects_raw_keys() {
        let node = key_node();
        let valid_secrets = key_secrets(Some("agent:prod-1"));

        // 1. Omitting ssh_key_id preserves valid agent:<id>
        let merged = merge_node_edit(
            &node,
            &valid_secrets,
            &json!({ "expected_updated_at": "2026-01-01T00:00:00.000Z", "label": "Updated" }),
        )
        .expect("omit ssh_key_id preserves valid agent ref");
        assert_eq!(merged["ssh_key_id"], json!("prod-1"));
        assert!(merged.get("private_key").is_none());

        // 2. Explicit empty ssh_key_id is rejected
        let err = merge_node_edit(
            &node,
            &valid_secrets,
            &json!({ "expected_updated_at": "2026-01-01T00:00:00.000Z", "ssh_key_id": "" }),
        )
        .expect_err("explicit empty ssh_key_id must fail");
        assert_eq!(err.code, "missing_ssh_key_id");
        assert_eq!(err.status, 400);

        // 3. Raw private_key / privateKey / passphrase rejected
        for field in ["private_key", "privateKey", "passphrase"] {
            let err = merge_node_edit(
                &node,
                &valid_secrets,
                &json!({ "expected_updated_at": "2026-01-01T00:00:00.000Z", field: "secret" }),
            )
            .expect_err("raw key field must be rejected");
            assert_eq!(err.code, "raw_private_key_rejected");
            assert_eq!(err.status, 400);
        }

        // 4. Legacy non-agent stored key requires rebind when ssh_key_id omitted
        let legacy = key_secrets(Some("-----BEGIN OPENSSH PRIVATE KEY-----"));
        let err = merge_node_edit(
            &node,
            &legacy,
            &json!({ "expected_updated_at": "2026-01-01T00:00:00.000Z", "label": "Renamed" }),
        )
        .expect_err("legacy raw key must require rebind");
        assert_eq!(err.code, "ssh_key_rebind_required");
        assert_eq!(err.status, 409);

        // 5. Rebinding legacy node by providing valid ssh_key_id succeeds
        let rebound = merge_node_edit(
            &node,
            &legacy,
            &json!({ "expected_updated_at": "2026-01-01T00:00:00.000Z", "ssh_key_id": "new_key-2" }),
        )
        .expect("providing valid ssh_key_id rebinds legacy node");
        assert_eq!(rebound["ssh_key_id"], json!("new_key-2"));

        // 6. Password mode remains compatible and rejects ssh_key_id
        let pw_err = merge_node_edit(
            &node,
            &valid_secrets,
            &json!({ "expected_updated_at": "2026-01-01T00:00:00.000Z", "auth_type": "password", "password": "pw", "ssh_key_id": "prod-1" }),
        )
        .expect_err("password mode must reject ssh_key_id");
        assert_eq!(pw_err.status, 400);
        let switched = merge_node_edit(
            &node,
            &valid_secrets,
            &json!({ "expected_updated_at": "2026-01-01T00:00:00.000Z", "auth_type": "password", "password": "pw" }),
        )
        .expect("switching key -> password succeeds");
        assert_eq!(switched["auth_type"], json!("password"));
        assert_eq!(switched["password"], json!("pw"));
        assert!(switched["ssh_key_id"].is_null());
    }
}
