//! Agent-backed SSH key references (`cluster/ssh-agent-ref.mjs`).
//!
//! Key-mode cluster nodes store only the unencrypted literal `agent:<id>` in
//! `cluster_nodes.private_key` with `passphrase` NULL. Signing happens inside a
//! dedicated single-identity OpenSSH agent listening on `/run/vm2api-ssh/<id>.sock`.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::error::{ClusterError, ClusterResult};

pub const AGENT_REF_PREFIX: &str = "agent:";
pub const AGENT_SOCKET_DIR: &str = "/run/vm2api-ssh";
pub const RAW_KEY_FIELDS: [&str; 3] = ["private_key", "privateKey", "passphrase"];

/// Matches `^[a-zA-Z0-9][a-zA-Z0-9_-]{0,47}$` (case-sensitive).
pub fn is_ssh_key_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 48 {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Build `agent:<id>` if `key_id` is a valid key alias.
pub fn agent_ref(key_id: &str) -> Option<String> {
    is_ssh_key_id(key_id).then(|| format!("{AGENT_REF_PREFIX}{key_id}"))
}

/// Extract `<id>` from a well-formed `agent:<id>` reference; returns `None` for any legacy PEM,
/// ciphertext, or malformed string.
pub fn parse_agent_ref(value: &str) -> Option<&str> {
    let rest = value.strip_prefix(AGENT_REF_PREFIX)?;
    is_ssh_key_id(rest).then_some(rest)
}

pub fn is_agent_ref(value: &str) -> bool {
    parse_agent_ref(value).is_some()
}

/// Production fixed socket path `/run/vm2api-ssh/<id>.sock`.
pub fn agent_socket_path(key_id: &str) -> Option<PathBuf> {
    agent_socket_path_in(Path::new(AGENT_SOCKET_DIR), key_id)
}

pub fn agent_socket_path_in(dir: &Path, key_id: &str) -> Option<PathBuf> {
    is_ssh_key_id(key_id).then(|| dir.join(format!("{key_id}.sock")))
}

pub fn raw_key_rejected() -> ClusterError {
    ClusterError::new(
        400,
        "raw_private_key_rejected",
        "不接受私钥或口令，请填写 SSH 密钥 ID",
    )
}

pub fn key_rebind_required() -> ClusterError {
    ClusterError::new(
        409,
        "ssh_key_rebind_required",
        "节点私钥配置已失效，请管理员重新绑定 SSH 密钥 ID",
    )
}

pub fn assert_no_raw_key_fields(input: &Value) -> ClusterResult<()> {
    if let Some(obj) = input.as_object() {
        if RAW_KEY_FIELDS.iter().any(|k| obj.contains_key(*k)) {
            return Err(raw_key_rejected());
        }
    }
    Ok(())
}

/// Reject anything other than `password` or `key` backed by a well-formed `agent:<id>` reference.
pub fn assert_connect_auth(auth_type: &str, private_key: Option<&str>) -> ClusterResult<()> {
    if auth_type == "password" {
        return Ok(());
    }
    if auth_type != "key" {
        return Err(ClusterError::new(
            400,
            "invalid_auth_type",
            "认证方式不合法",
        ));
    }
    if !private_key.is_some_and(is_agent_ref) {
        return Err(key_rebind_required());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_key_id_and_agent_ref_strictly() {
        assert!(is_ssh_key_id("a"));
        assert!(is_ssh_key_id("Prod_Node-01"));
        assert!(is_ssh_key_id(&"A".repeat(48)));
        assert!(!is_ssh_key_id(""));
        assert!(!is_ssh_key_id(&"A".repeat(49)));
        assert!(!is_ssh_key_id("-bad"));
        assert!(!is_ssh_key_id("_bad"));
        assert!(!is_ssh_key_id("../escape"));
        assert!(!is_ssh_key_id("a/b"));
        assert!(!is_ssh_key_id("a b"));

        assert_eq!(agent_ref("Prod_Node-01").as_deref(), Some("agent:Prod_Node-01"));
        assert_eq!(parse_agent_ref("agent:Prod_Node-01"), Some("Prod_Node-01"));
        assert_eq!(parse_agent_ref("-----BEGIN OPENSSH PRIVATE KEY-----"), None);
        assert_eq!(parse_agent_ref("enc:v1:abc:def:ghi"), None);
        assert_eq!(
            agent_socket_path("Prod_Node-01"),
            Some(PathBuf::from("/run/vm2api-ssh/Prod_Node-01.sock"))
        );

        assert_eq!(
            assert_no_raw_key_fields(&json!({"private_key": "x"})).unwrap_err().code,
            "raw_private_key_rejected"
        );
        assert_eq!(
            assert_no_raw_key_fields(&json!({"privateKey": "x"})).unwrap_err().code,
            "raw_private_key_rejected"
        );
        assert_eq!(
            assert_no_raw_key_fields(&json!({"passphrase": ""})).unwrap_err().code,
            "raw_private_key_rejected"
        );
        assert_eq!(
            assert_connect_auth("key", Some("legacy-pem")).unwrap_err().code,
            "ssh_key_rebind_required"
        );
        assert!(assert_connect_auth("key", Some("agent:Prod_Node-01")).is_ok());
    }
}
