//! The node's Docker Engine API over its SSH link (`docker-remote.mjs:20 sshDocker`): every
//! request opens one `connectUnixSocket(client, /var/run/docker.sock, { docker: true })`
//! stream and hands it to vm2-slot's Engine client, so request heads, bodies, timeouts and
//! error mapping are the ones already proven against Node (vm2-slot slotexec goldens).

use std::sync::Arc;
use std::time::Duration;

use vm2_slot::docker_engine::{DOCKER_SOCKET_PATH, DockerConnector, Engine, EngineError};

use crate::ssh::bridge::{Bridges, UnixOpts, connect_unix_socket};
use crate::ssh::link::Conn;
use crate::ssh::session::{BoxIo, SshSession};

/// Connector bound to one live connection.
#[derive(Clone)]
pub struct SshDockerConnector {
    pub session: Arc<dyn SshSession>,
    pub bridges: Arc<Bridges>,
    pub long: bool,
}

impl SshDockerConnector {
    pub fn new(conn: &Conn) -> Self {
        Self {
            session: conn.session.clone(),
            bridges: conn.bridges.clone(),
            long: false,
        }
    }
}

impl DockerConnector for SshDockerConnector {
    type Io = BoxIo;

    async fn connect(&self) -> Result<BoxIo, EngineError> {
        let opts = UnixOpts {
            docker: true,
            long: self.long,
            wait: Duration::from_millis(crate::ssh::bridge::BRIDGE_WAIT_MS),
        };
        connect_unix_socket(&*self.session, &self.bridges, DOCKER_SOCKET_PATH, opts)
            .await
            .map_err(|e| to_engine_error(&e))
    }
}

/// A `ClusterError` from the transport, as the Engine client's error (status/code kept;
/// `http_status` none = the daemon never answered, never "gone").
pub fn to_engine_error(e: &crate::ClusterError) -> EngineError {
    EngineError {
        status: e.status,
        code: leak_code(&e.code),
        message: e.message.clone(),
        http_status: None,
    }
}

/// Engine errors carry `&'static str` codes; transport codes are a small fixed set.
fn leak_code(code: &str) -> &'static str {
    const KNOWN: &[&str] = &[
        "streamlocal_failed",
        "unix_bridge_failed",
        "bridge_busy",
        "bridge_wait_timeout",
        "bridge_wait_aborted",
        "bridge_link_closed",
        "exec_failed",
        "exec_timeout",
        "node_not_ready",
    ];
    KNOWN
        .iter()
        .find(|k| **k == code)
        .copied()
        .unwrap_or("docker_unavailable")
}

/// `sshDocker(client)` as an Engine client (`public_ip` = the node's host for host-network containers).
pub fn node_engine(conn: &Conn, public_ip: &str) -> Engine<SshDockerConnector> {
    Engine::new(SshDockerConnector::new(conn), public_ip)
}
