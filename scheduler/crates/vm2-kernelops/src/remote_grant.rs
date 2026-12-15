//! `projectRemoteGrant(vm, code)` (vm/crag-license.mjs:1183): copy the installation grant
//! (`CRAGU1.…`) into a cluster slot's `run/crag-license/registration.code` over the node's SSH
//! session — skipped when the node already holds an offline license, a subscription permit or
//! the same grant. The production [`vm2_panel::p8::wiring::RemoteGrant`].

use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use vm2_cluster::manager::{ClusterManager, remote_slot_dir, remote_slot_owner};
use vm2_cluster::remote_fs::{
    NameRng, OsRng, Owner, private_directories_script, read_remote_file_no_follow, run_remote,
    write_remote_file,
};
use vm2_cluster::ssh::session::{SshSession, shell_quote};
use vm2_crag::subscription::BoxFut;

/// `(session, remoteSlotDir(host, vmId), owner when the SSH user is root)`.
pub type NodeSession = (Arc<dyn SshSession>, String, Option<Owner>);

/// The node side the grant writer needs (a seam so tests can use a fake session).
pub trait NodeSessions: Send + Sync {
    /// `nodeSession(nodeId)` → (session, `remoteSlotDir(host, vmId)`, owner when the SSH user is root).
    fn session<'a>(
        &'a self,
        node_id: &'a str,
        vm: &'a Value,
    ) -> BoxFut<'a, Result<NodeSession, String>>;
}

/// [`NodeSessions`] over the cluster manager.
pub struct ManagerSessions {
    pub mgr: Arc<ClusterManager>,
    pub env: vm2_slot::env::SlotEnv,
}

impl NodeSessions for ManagerSessions {
    fn session<'a>(
        &'a self,
        node_id: &'a str,
        vm: &'a Value,
    ) -> BoxFut<'a, Result<NodeSession, String>> {
        Box::pin(async move {
            let conn = self.mgr.conn(node_id).map_err(|e| e.code.clone())?;
            let host = self
                .mgr
                .remote_host(node_id)
                .await
                .map_err(|e| e.code.clone())?;
            let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
            let slot = vm2_slot::owner::slot_runtime_owner(
                &vm2_slot::json_bridge::from_serde(vm),
                &self.env,
            )
            .ids()
            .unwrap_or((0, 0));
            let owner = (host.uid == 0).then(|| {
                let (uid, gid) = remote_slot_owner(&host, slot);
                Owner { uid, gid }
            });
            Ok((conn.session.clone(), remote_slot_dir(&host, id), owner))
        })
    }
}

pub struct ClusterRemoteGrant {
    pub sessions: Arc<dyn NodeSessions>,
    pub rng: Arc<dyn NameRng>,
}

impl ClusterRemoteGrant {
    pub fn new(sessions: Arc<dyn NodeSessions>) -> Self {
        Self {
            sessions,
            rng: Arc::new(OsRng),
        }
    }

    /// `projectRemoteGrant(vm, code)` → whether a file was written.
    pub async fn project_grant(&self, vm: &Value, code: &str) -> Result<bool, String> {
        let node = vm
            .get("node_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(node) = node else {
            return Ok(false);
        };
        let (session, slot_dir, owner) = self.sessions.session(node, vm).await?;
        let dir = format!("{slot_dir}/run/crag-license");
        let file = format!("{dir}/registration.code");
        let current = read_remote_file_no_follow(session.as_ref(), &file, Some(32768))
            .await
            .map_err(|e| e.code.clone())?;
        let text = current
            .map(|b| String::from_utf8_lossy(&b).trim().to_string())
            .unwrap_or_default();
        if text.starts_with("CRAGL1.")
            || vm2_crag::license::slot::selects_subscription(&text)
            || text == code
        {
            return Ok(false);
        }
        let run_dir = &dir[..dir.rfind('/').unwrap_or(dir.len())];
        let quoted = shell_quote(run_dir);
        let chown = owner
            .map(|o| format!(" && chown {}:{} {quoted}", o.uid, o.gid))
            .unwrap_or_default();
        run_remote(
            session.as_ref(),
            &format!(
                "umask 077 && mkdir -p {quoted} && chmod 700 {quoted}{chown} && {}",
                private_directories_script(std::slice::from_ref(&dir), owner)
            ),
            Some(Duration::from_millis(20_000)),
            None,
        )
        .await
        .map_err(|e| e.code.clone())?;
        let sftp = session
            .sftp()
            .await
            .map_err(|e| format!("sftp_failed: {}", e.message))?;
        write_remote_file(
            sftp.as_ref(),
            self.rng.as_ref(),
            &file,
            format!("{code}\n").as_bytes(),
            0o600,
            owner,
            None,
        )
        .await
        .map_err(|e| e.code.clone())?;
        Ok(true)
    }
}

impl vm2_panel::p8::wiring::RemoteGrant for ClusterRemoteGrant {
    fn project<'a>(&'a self, vm: &'a Value, code: &'a str) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move { self.project_grant(vm, code).await.map(|_| ()) })
    }
}
