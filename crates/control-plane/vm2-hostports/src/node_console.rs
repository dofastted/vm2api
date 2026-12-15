//! vm2-panel's [`NodeConsole`] over vm2-cluster's manager (`cluster-manager.mjs` :940-947
//! `client(id)`, :1244-1252 `openShell(id, { cols, rows })`): an SSH PTY on the node's one
//! long-lived link.

use async_trait::async_trait;
use bytes::Bytes;
use std::sync::Arc;
use tokio::sync::mpsc;
use vm2_cluster::ssh::session::{ShellIn, ShellOut, SshSession};
use vm2_panel::ws::console::{NodeCheck, NodeConsole, NodeShell, NodeShellEvent, NodeShellInput};

/// Where the node's connection comes from (production: [`ManagerNodes`]).
pub trait NodeLinks: Send + Sync {
    /// `manager.client(id)`: `Ok(session)`, or the `(status, code, message)` refusal.
    fn session(&self, node_id: &str) -> Result<Arc<dyn SshSession>, (u16, String, String)>;
}

/// [`NodeLinks`] over `ClusterManager::conn`.
pub struct ManagerNodes(pub Arc<vm2_cluster::manager::ClusterManager>);

impl NodeLinks for ManagerNodes {
    fn session(&self, node_id: &str) -> Result<Arc<dyn SshSession>, (u16, String, String)> {
        self.0
            .conn(node_id)
            .map(|c| c.session)
            .map_err(|e| (e.status, e.code.to_string(), e.message))
    }
}

/// The production node terminal.
pub struct ClusterNodeConsole(pub Arc<dyn NodeLinks>);

#[async_trait]
impl NodeConsole for ClusterNodeConsole {
    fn check_node(&self, node_id: &str) -> NodeCheck {
        match self.0.session(node_id) {
            Ok(_) => NodeCheck::Ready,
            Err((404, _, _)) => NodeCheck::Missing,
            // `节点未连接（<state>）`: keep the state the manager reported.
            Err((_, _, message)) => NodeCheck::NotReady(
                message
                    .strip_prefix("节点未连接（")
                    .and_then(|m| m.strip_suffix('）'))
                    .unwrap_or(&message)
                    .to_owned(),
            ),
        }
    }

    async fn open_shell(&self, node_id: &str, cols: u32, rows: u32) -> Result<NodeShell, String> {
        let session = self.0.session(node_id).map_err(|(_, _, m)| m)?;
        // ClusterError(502, 'shell_failed', `打开终端失败：${err.message}`).
        let ch = session
            .shell(cols, rows)
            .await
            .map_err(|e| format!("打开终端失败：{}", e.message))?;
        let (ev_tx, ev_rx) = mpsc::channel::<NodeShellEvent>(64);
        let (in_tx, mut in_rx) = mpsc::channel::<NodeShellInput>(256);
        let mut out = ch.output;
        let to_shell = ch.input;
        tokio::spawn(async move {
            while let Some(m) = out.recv().await {
                let ev = match m {
                    ShellOut::Data(d) => NodeShellEvent::Data(Bytes::from(d)),
                    ShellOut::Exit(c) => NodeShellEvent::Exit(c),
                };
                if ev_tx.send(ev).await.is_err() {
                    break;
                }
            }
        });
        tokio::spawn(async move {
            while let Some(m) = in_rx.recv().await {
                let msg = match m {
                    NodeShellInput::Data(d) => ShellIn::Data(d.to_vec()),
                    NodeShellInput::Window { cols, rows } => ShellIn::Window { cols, rows },
                };
                if to_shell.send(msg).await.is_err() {
                    break;
                }
            }
            // Input closed: dropping `to_shell` closes the SSH channel (`stream.close()`).
        });
        Ok(NodeShell {
            output: ev_rx,
            input: in_tx,
        })
    }
}
