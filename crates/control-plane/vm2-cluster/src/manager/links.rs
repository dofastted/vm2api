use std::sync::Arc;
use std::time::Duration;

use crate::error::{ClusterError, ClusterResult};
use crate::ssh::auth::Credentials;
use crate::ssh::bridge::forward_out;
use crate::ssh::client::ConnectTarget;
use crate::ssh::link::{Conn, LinkState, SshLink};
use crate::ssh::session::BoxIo;

use super::{ClusterManager, NodeGone, PrewarmedLink};

impl ClusterManager {
    pub async fn prewarm_links(self: &Arc<Self>) -> ClusterResult<()> {
        let nodes = self.repo.list().await?;
        for node in &nodes {
            let id = node.id();
            let already_linked = self.links.lock().contains_key(&id);
            let already_prewarmed = self.prewarmed.lock().contains_key(&id);
            if already_linked || already_prewarmed {
                continue;
            }
            let fp = self
                .warm_node_fingerprint(node, &nodes)
                .await
                .unwrap_or_default();
            let link = SshLink::new(&id, self.connector(&id), self.clock.clone());
            self.prewarmed.lock().insert(
                id,
                PrewarmedLink {
                    link: link.clone(),
                    fingerprint: fp,
                },
            );
            link.start();
        }
        Ok(())
    }

    pub async fn prewarm_ready(&self, timeout: Duration, poll: Duration) -> (usize, usize) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            // Snapshot `prewarmed` and `links` independently to avoid deadlock with `attach_with_fingerprint`.
            let mut links: Vec<Arc<SshLink>> = self
                .prewarmed
                .lock()
                .values()
                .map(|w| w.link.clone())
                .collect();
            links.extend(self.links.lock().values().cloned());
            let ready = links
                .iter()
                .filter(|l| l.state() == LinkState::Ready)
                .count();
            if ready == links.len() || tokio::time::Instant::now() >= deadline {
                return (ready, links.len());
            }
            tokio::time::sleep(poll).await;
        }
    }

    pub(super) async fn jump_sock(
        &self,
        jump: Option<&str>,
        host: &str,
        port: u16,
    ) -> ClusterResult<Option<BoxIo>> {
        let Some(j) = jump else { return Ok(None) };
        let link = self
            .links
            .lock()
            .get(j)
            .cloned()
            .ok_or_else(|| ClusterError::new(400, "invalid_jump", "跳板节点不存在"))?;
        let conn = link
            .conn()
            .ok_or_else(|| ClusterError::new(503, "jump_not_ready", "跳板节点未连接"))?;
        Ok(Some(forward_out(&*conn.session, host, port).await?))
    }

    pub(super) async fn target_for(&self, id: &str) -> ClusterResult<ConnectTarget> {
        let node = self.repo.get(id).await?;
        let secrets = self.repo.secrets(id).await?;
        let (Some(node), Some(secrets)) = (node, secrets) else {
            return Err(ClusterError::new(404, "node_not_found", "节点不存在"));
        };
        let creds = Credentials {
            username: node.username(),
            auth_type: node.auth_type(),
            password: secrets.password,
            private_key: secrets.private_key,
            passphrase: secrets.passphrase,
        };
        let mut t = ConnectTarget::new(&node.host(), node.port(), creds, node.host_key_sha256());
        t.sock = self
            .jump_sock(node.jump_node_id().as_deref(), &node.host(), node.port())
            .await?;
        Ok(t)
    }

    pub fn link(&self, id: &str) -> Option<Arc<SshLink>> {
        self.links.lock().get(id).cloned()
    }

    pub fn conn(&self, id: &str) -> ClusterResult<Conn> {
        let link = self
            .link(id)
            .ok_or_else(|| ClusterError::new(404, "node_not_found", "节点不存在"))?;
        link.conn().ok_or_else(|| {
            ClusterError::new(
                409,
                "node_not_ready",
                format!("节点未连接（{}）", link.state().as_str()),
            )
        })
    }

    pub async fn ensure_link_ready(&self, node_id: &str, timeout: Duration) -> ClusterResult<()> {
        let link = self
            .link(node_id)
            .ok_or_else(|| ClusterError::new(404, "node_not_found", "节点不存在"))?;
        if link.conn().is_some() {
            return Ok(());
        }
        if link.state() != LinkState::Connecting {
            link.reconnect();
        }
        link.wait_for(timeout, |s| {
            matches!(s, LinkState::Ready | LinkState::Error | LinkState::Backoff)
        })
        .await;
        if link.conn().is_none() {
            let detail = link
                .error()
                .map(|e| format!("：{}", e.message))
                .unwrap_or_default();
            return Err(ClusterError::new(
                409,
                "node_not_ready",
                format!("节点未连接（{}）{detail}", link.state().as_str()),
            ));
        }
        Ok(())
    }

    pub async fn confirm_node_unreachable(
        &self,
        id: &str,
        timeout: Duration,
    ) -> ClusterResult<NodeGone> {
        let link = self.link(id);
        let Some(link) = link.filter(|_| true) else {
            return Ok(NodeGone {
                state: "missing".into(),
                error: None,
            });
        };
        if self.repo.get(id).await?.is_none() {
            return Ok(NodeGone {
                state: "missing".into(),
                error: None,
            });
        }
        if !self.direct_healthy(id) {
            if let Err(e) = self.ensure_link_ready(id, timeout).await {
                if e.code != "node_not_ready" {
                    return Err(e);
                }
            }
            let st = link.state();
            if matches!(st, LinkState::Backoff | LinkState::Error) {
                return Ok(NodeGone {
                    state: st.as_str().into(),
                    error: link.error().map(|e| e.code),
                });
            }
        }
        let msg = if link.state() == LinkState::Connecting {
            "节点仍在连接中，稍后再试"
        } else {
            "节点仍可连接，请用普通删除清理节点上的容器"
        };
        Err(ClusterError::new(409, "node_reachable", msg))
    }

    pub fn reconnect(&self, id: &str) -> ClusterResult<()> {
        let link = self
            .link(id)
            .ok_or_else(|| ClusterError::new(404, "node_not_found", "节点不存在"))?;
        link.reconnect();
        Ok(())
    }
}
