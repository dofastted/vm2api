use async_trait::async_trait;
use bytes::Bytes;
use std::sync::Arc;
use tokio::sync::mpsc;
use vm2_cluster::ssh::session::{ShellIn, ShellOut, SshSession};
use vm2_panel::ws::console::{NodeCheck, NodeConsole, NodeShell, NodeShellEvent, NodeShellInput};

pub trait NodeLinks: Send + Sync {
    fn session(&self, node_id: &str) -> Result<Arc<dyn SshSession>, (u16, String, String)>;
}

pub struct ManagerNodes(pub Arc<vm2_cluster::manager::ClusterManager>);

impl NodeLinks for ManagerNodes {
    fn session(&self, node_id: &str) -> Result<Arc<dyn SshSession>, (u16, String, String)> {
        self.0
            .conn(node_id)
            .map(|c| c.session)
            .map_err(|e| (e.status, e.code.to_string(), e.message))
    }
}

pub struct ClusterNodeConsole(pub Arc<dyn NodeLinks>);

#[async_trait]
impl NodeConsole for ClusterNodeConsole {
    fn check_node(&self, node_id: &str) -> NodeCheck {
        match self.0.session(node_id) {
            Ok(_) => NodeCheck::Ready,
            Err((404, _, _)) => NodeCheck::Missing,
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
            // Dropping `to_shell` closes the SSH channel when input ends.
        });
        Ok(NodeShell {
            output: ev_rx,
            input: in_tx,
        })
    }
}
