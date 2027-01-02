use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::error::{ClusterError, ClusterResult};
use crate::node_host::NodeHost;
use crate::relay::{ConnSource, DialDirect, RemotePath, SocketRelay};
use crate::ssh::link::LinkState;
use crate::ssh::session::BoxIo;

use super::{BridgeGuard, ClusterManager, DataPath, SlotRelayGuard, SlotRelays};

impl ClusterManager {
    pub fn slot_data_path(&self, node_id: &str, vm_id: &str) -> DataPath {
        let link = self.link(node_id);
        let state = link.as_ref().map(|l| l.state());
        if state == Some(LinkState::Ready) {
            return DataPath::Ssh;
        }
        let relays_alive = self.slot_relays.lock().get(vm_id).is_some_and(|r| {
            r.node_id == node_id
                && link.as_ref().is_some_and(|cur| Arc::ptr_eq(&r.link, cur))
                && r.kernel.alive()
        });
        if matches!(state, Some(LinkState::Backoff | LinkState::Connecting))
            && relays_alive
            && self.direct_healthy(node_id)
        {
            return DataPath::Direct;
        }
        DataPath::Offline
    }

    pub async fn ensure_slot_relays(
        self: &Arc<Self>,
        node_id: &str,
        vm_id: &str,
    ) -> ClusterResult<(PathBuf, PathBuf)> {
        let (kp, wp, _) = self
            .ensure_slot_relays_inner(node_id, vm_id, false, None)
            .await?;
        Ok((kp, wp))
    }

    pub(super) async fn ensure_slot_relays_inner(
        self: &Arc<Self>,
        node_id: &str,
        vm_id: &str,
        force: bool,
        expected_epoch: Option<u64>,
    ) -> ClusterResult<(PathBuf, PathBuf, bool)> {
        #[cfg(test)]
        {
            let barrier = self.pre_slot_bind_barrier.lock().clone();
            if let Some(b) = barrier {
                b.wait().await;
            }
        }
        let slock = self.slot_relay_lock(vm_id);
        let guard = SlotRelayGuard::lock(&slock, vm_id);
        self.require_leader("槽位中继绑定")?;
        let (start_epoch, link) = {
            let links = self.links.lock();
            let ep = self.activation_epoch.load(Ordering::Acquire);
            if let Some(expected) = expected_epoch
                && ep != expected
            {
                return Err(ClusterError::new(
                    409,
                    "not_leader",
                    "Leader 提升过程中失去领导权",
                ));
            }
            let link = links
                .get(node_id)
                .cloned()
                .ok_or_else(|| ClusterError::new(404, "node_not_found", "节点不存在"))?;
            if !force {
                let relays = self.slot_relays.lock();
                if let Some(r) = relays.get(vm_id)
                    && r.node_id == node_id
                    && Arc::ptr_eq(&r.link, &link)
                    && r.kernel.alive()
                    && r.worker.alive()
                {
                    return Ok((
                        r.kernel.socket_path.clone(),
                        r.worker.socket_path.clone(),
                        false,
                    ));
                }
            }
            (ep, link)
        };
        self.drop_slot_relays_locked(vm_id, &guard);
        let (kp, wp) = self.slot_relay_paths(node_id, vm_id);
        let mk = |name: &'static str, path: PathBuf| {
            let l = link.clone();
            let conn: ConnSource = Arc::new(move || l.conn());
            let me = Arc::downgrade(self);
            let nid = node_id.to_string();
            let vid = vm_id.to_string();
            let remote: RemotePath = Arc::new(move || {
                let me = me.clone();
                let nid = nid.clone();
                let vid = vid.clone();
                Box::pin(async move {
                    let m = me.upgrade().ok_or_else(|| {
                        ClusterError::new(503, "cluster_unavailable", "集群未初始化")
                    })?;
                    Ok(format!(
                        "{}/vms/{vid}/run/{name}",
                        m.remote_host(&nid).await?.root
                    ))
                })
            });
            let me = Arc::downgrade(self);
            let nid = node_id.to_string();
            let vid = vm_id.to_string();
            let kind = name.trim_end_matches(".sock");
            let dial: DialDirect = Arc::new(move || {
                let me = me.clone();
                let nid = nid.clone();
                let vid = vid.clone();
                Box::pin(async move {
                    match me.upgrade() {
                        Some(m) => m.dial_direct(&nid, &vid, kind).await,
                        None => None,
                    }
                })
            });
            SocketRelay::new(path, remote, conn, false, Some(dial))
        };
        let kernel = mk("kernel.sock", kp.clone());
        let worker = mk("worker.sock", wp.clone());
        if let Err(e) = kernel.start() {
            kernel.stop(false);
            worker.stop(false);
            return Err(e);
        }
        if let Err(e) = worker.start() {
            kernel.stop(true);
            worker.stop(false);
            if !self.slot_relays.lock().contains_key(vm_id)
                && let Some(dir) = kp.parent()
            {
                let _ = std::fs::remove_dir(dir);
            }
            return Err(e);
        }
        #[cfg(test)]
        {
            let hook = self.before_slot_publish_hook.lock().clone();
            if let Some(f) = hook {
                f(node_id, vm_id, &link);
            }
        }
        let published = {
            let links = self.links.lock();
            let mut relays = self.slot_relays.lock();
            let cur_epoch = self.activation_epoch.load(Ordering::Acquire);
            let still_valid = self.is_leader()
                && expected_epoch.is_none_or(|ep| ep == cur_epoch)
                && cur_epoch == start_epoch
                && links
                    .get(node_id)
                    .is_some_and(|cur| Arc::ptr_eq(cur, &link));
            if still_valid {
                relays.insert(
                    vm_id.to_string(),
                    SlotRelays {
                        node_id: node_id.to_string(),
                        link: link.clone(),
                        kernel: kernel.clone(),
                        worker: worker.clone(),
                        activation_epoch: cur_epoch,
                    },
                );
                true
            } else {
                false
            }
        };
        if !published {
            // Inode-checked stop + empty-only `remove_dir`; never `remove_dir_all` on shared blue/green socket dirs.
            kernel.stop(true);
            worker.stop(true);
            if !self.slot_relays.lock().contains_key(vm_id)
                && let Some(dir) = kp.parent()
            {
                let _ = std::fs::remove_dir(dir);
            }
            return Err(ClusterError::new(
                409,
                "not_leader",
                "槽位中继绑定期间领导权或节点连接已变更",
            ));
        }
        Ok((kp, wp, true))
    }

    pub(super) fn drop_slot_relays_locked(&self, vm_id: &str, guard: &SlotRelayGuard<'_>) {
        debug_assert_eq!(guard.vm_id, vm_id);
        let Some(r) = self.slot_relays.lock().remove(vm_id) else {
            return;
        };
        #[cfg(test)]
        {
            let hook = self.after_slot_drop_remove_hook.lock().clone();
            if let Some(f) = hook {
                f(vm_id);
            }
        }
        r.kernel.stop(r.kernel.snapshot().listening);
        r.worker.stop(r.worker.snapshot().listening);
        if !self.slot_relays.lock().contains_key(vm_id)
            && let Some(dir) = r.kernel.socket_path.parent()
        {
            let _ = std::fs::remove_dir(dir);
        }
    }

    pub fn drop_slot_relays(&self, vm_id: &str) {
        let slock = self.slot_relay_lock(vm_id);
        let guard = SlotRelayGuard::lock(&slock, vm_id);
        self.drop_slot_relays_locked(vm_id, &guard);
    }

    #[cfg(test)]
    pub fn has_slot_relays(&self, vm_id: &str) -> bool {
        self.slot_relays.lock().contains_key(vm_id)
    }

    pub fn slot_bridge_alive(&self, node_id: &str, vm_id: &str) -> (bool, bool) {
        let bridge = self.bridges.lock().get(node_id).is_some_and(|b| b.alive());
        let (ready, relays) = {
            let links = self.links.lock();
            let cur_link = links.get(node_id);
            let ready = cur_link.is_some_and(|l| l.state() == LinkState::Ready);
            let relays = self.slot_relays.lock().get(vm_id).is_some_and(|r| {
                r.node_id == node_id
                    && cur_link.is_some_and(|cur| Arc::ptr_eq(&r.link, cur))
                    && r.kernel.alive()
                    && r.worker.alive()
            });
            (ready, relays)
        };
        (ready, bridge && relays)
    }

    pub fn node_ids(&self) -> Vec<String> {
        self.links.lock().keys().cloned().collect()
    }

    pub async fn heal_slot_bridges(
        self: &Arc<Self>,
        node_id: &str,
        vm_id: &str,
        force: bool,
    ) -> ClusterResult<Vec<&'static str>> {
        let mut healed = Vec::new();
        {
            self.bridge_test_point(node_id, "pre_guard");
            let block = self.bridge_lock(node_id);
            let guard = BridgeGuard::lock(&block, node_id);
            self.require_leader("槽位中继修复")?;
            let needs_bridge = self.bridges.lock().get(node_id).is_none_or(|b| !b.alive());
            if needs_bridge
                && let Some(link) = self.link(node_id)
                && self.start_bridge_relay_locked(node_id, &link, None, &guard)?
            {
                healed.push("bridge");
            }
        }
        let (_, _, rebuilt) = self
            .ensure_slot_relays_inner(node_id, vm_id, force, None)
            .await?;
        if rebuilt {
            healed.push("relay");
        }
        Ok(healed)
    }

    pub async fn connect_slot_agent_socket(
        &self,
        node_id: &str,
        vm_id: &str,
        wait: Duration,
    ) -> ClusterResult<BoxIo> {
        self.assert_linux_node(node_id, "KVM Slot Agent 连接")
            .await?;
        let conn = self.conn(node_id)?;
        let host = self.remote_host(node_id).await?;
        let sock = format!("{}/vms/{vm_id}/kvm/agent.sock", host.root);
        crate::ssh::bridge::connect_unix_socket(
            &*conn.session,
            &conn.bridges,
            &sock,
            crate::ssh::bridge::UnixOpts {
                docker: false,
                long: false,
                wait,
            },
        )
        .await
    }

    pub async fn read_slot_agent_token(&self, node_id: &str, vm_id: &str) -> ClusterResult<String> {
        self.assert_linux_node(node_id, "KVM Slot Agent 令牌读取")
            .await?;
        let conn = self.conn(node_id)?;
        let host = self.remote_host(node_id).await?;
        let path = format!("{}/vms/{vm_id}/kvm/.agent-token", host.root);
        let raw = crate::remote_fs::read_remote_file_no_follow(&*conn.session, &path, None).await?;
        let Some(bytes) = raw else {
            return Err(ClusterError::new(
                502,
                "agent_token_missing",
                format!("远端节点 {node_id} 槽位 {vm_id} 缺少 .agent-token"),
            ));
        };
        let token = crate::ssh::text::js_trim(&String::from_utf8_lossy(&bytes)).to_lowercase();
        if token.len() != 64
            || !token
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(ClusterError::new(
                502,
                "invalid_token",
                format!("远端节点 {node_id} 槽位 {vm_id} 的 .agent-token 格式非法"),
            ));
        }
        Ok(token)
    }
}

pub fn remote_slot_dir(host: &NodeHost, vm_id: &str) -> String {
    format!("{}/vms/{vm_id}", host.root)
}

pub fn remote_slot_owner(host: &NodeHost, slot_owner: (u32, u32)) -> (u32, u32) {
    if host.uid == 0 {
        slot_owner
    } else {
        (host.uid, host.gid)
    }
}

pub fn parent(p: &Path) -> PathBuf {
    p.parent().map(Path::to_path_buf).unwrap_or_default()
}
