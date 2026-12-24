//! Loopback SOCKS5 front for a node's own exit (`cluster/node-egress-socks.mjs`).
//!
//! A node slot bound to node-local egress leaves from the node's IP; requests the control
//! plane makes for that slot (OAuth exchange / refresh, test chat, geo lookup) must leave from
//! the same IP, so every CONNECT becomes a `direct-tcpip` channel on the node's SSH link (the
//! node's sshd resolves and dials). A link that is not ready fails the CONNECT; there is no
//! fallback to the control plane's own route. Username = node id, password = a per-process
//! secret (other local users can reach 127.0.0.1 but cannot borrow a node's exit).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::error::ClusterError;
use crate::relay::splice;
use crate::ssh::session::BoxIo;

pub const HANDSHAKE_TIMEOUT_MS: u64 = 15_000;
pub const MAX_CONNECTIONS: usize = 2048;
pub const MAX_CONNECTIONS_CEILING: usize = 65_536;

pub const REPLY_OK: u8 = 0x00;
pub const REPLY_FAILURE: u8 = 0x01;
pub const REPLY_NOT_ALLOWED: u8 = 0x02;
pub const REPLY_HOST_UNREACHABLE: u8 = 0x04;
pub const REPLY_REFUSED: u8 = 0x05;
pub const REPLY_CMD_UNSUPPORTED: u8 = 0x07;
pub const REPLY_ATYP_UNSUPPORTED: u8 = 0x08;

/// `resolveNodeEgressMaxConnections(env)`.
pub fn resolve_max_connections(raw: Option<&str>) -> usize {
    let Some(r) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return MAX_CONNECTIONS;
    };
    match r.parse::<f64>() {
        Ok(n) if n.fract() == 0.0 && n >= 1.0 => (n as usize).min(MAX_CONNECTIONS_CEILING),
        _ => MAX_CONNECTIONS,
    }
}

/// `replyFor(err)`.
pub fn reply_for(err: &ClusterError) -> u8 {
    let t = err.message.to_lowercase();
    if t.contains("prohibited") {
        return REPLY_NOT_ALLOWED;
    }
    if t.contains("refused") {
        return REPLY_REFUSED;
    }
    if matches!(
        err.code.as_str(),
        "node_not_ready" | "node_not_found" | "cluster_unavailable"
    ) {
        return REPLY_FAILURE;
    }
    REPLY_HOST_UNREACHABLE
}

/// `[5, code, 0, 1, 0,0,0,0, 0,0]`.
pub fn reply_bytes(code: u8) -> [u8; 10] {
    [0x05, code, 0x00, 0x01, 0, 0, 0, 0, 0, 0]
}

/// Opens `direct-tcpip` from a node (`openNodeChannel(clientFor(nodeId), host, port)`).
pub type OpenChannel = Arc<
    dyn Fn(String, String, u16) -> Pin<Box<dyn Future<Output = Result<BoxIo, ClusterError>> + Send>>
        + Send
        + Sync,
>;

pub struct NodeEgressSocks {
    secret: String,
    port: u16,
    host: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for NodeEgressSocks {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl NodeEgressSocks {
    /// `createNodeEgressSocks({ openChannel, host, maxConnections }).listen()`.
    pub async fn start(open: OpenChannel, max_connections: usize) -> std::io::Result<Self> {
        let host = "127.0.0.1".to_string();
        let secret = vm2_slot::util::random_hex(24)?;
        let listener = TcpListener::bind((host.as_str(), 0)).await?;
        let port = listener.local_addr()?.port();
        let live = Arc::new(AtomicUsize::new(0));
        let sec = secret.clone();
        let task = tokio::spawn(async move {
            loop {
                let sock = match listener.accept().await {
                    Ok((sock, _)) => sock,
                    Err(e) => {
                        tracing::warn!(error = %e, "egress socks accept failed; retrying");
                        tokio::time::sleep(crate::relay::ACCEPT_RETRY).await;
                        continue;
                    }
                };
                if live.load(Ordering::Relaxed) >= max_connections {
                    drop(sock);
                    continue;
                }
                live.fetch_add(1, Ordering::Relaxed);
                let live2 = live.clone();
                let open = open.clone();
                let sec = sec.clone();
                tokio::spawn(async move {
                    serve(sock, open, sec).await;
                    live2.fetch_sub(1, Ordering::Relaxed);
                });
            }
        });
        Ok(Self {
            secret,
            port,
            host,
            task,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// `nodeEgressProxyUrl(nodeId)`: `socks5h://<node>:<secret>@127.0.0.1:<port>`.
    pub fn url(&self, node_id: &str) -> String {
        format!(
            "socks5h://{}:{}@{}:{}",
            vm2_slot::docker_engine::encode_uri_component(node_id),
            self.secret,
            self.host,
            self.port
        )
    }
}

async fn serve(mut sock: TcpStream, open: OpenChannel, secret: String) {
    let hs = tokio::time::timeout(
        Duration::from_millis(HANDSHAKE_TIMEOUT_MS),
        handshake(&mut sock, &secret),
    )
    .await;
    let Ok(Ok(Some((user, host, port)))) = hs else {
        return;
    };
    let ch = match open(user, host, port).await {
        Ok(c) => c,
        Err(e) => {
            let _ = sock.write_all(&reply_bytes(reply_for(&e))).await;
            let _ = sock.shutdown().await;
            return;
        }
    };
    if sock.write_all(&reply_bytes(REPLY_OK)).await.is_err() {
        return;
    }
    splice(sock, ch).await;
}

/// The SOCKS5 greeting, user/password auth and CONNECT request; `Ok(None)` = answered and done.
async fn handshake(
    sock: &mut TcpStream,
    secret: &str,
) -> std::io::Result<Option<(String, String, u16)>> {
    let mut b2 = [0u8; 2];
    sock.read_exact(&mut b2).await?;
    if b2[0] != 0x05 || b2[1] == 0 {
        return Ok(None);
    }
    let mut methods = vec![0u8; b2[1] as usize];
    sock.read_exact(&mut methods).await?;
    if !methods.contains(&0x02) {
        sock.write_all(&[0x05, 0xff]).await?;
        sock.shutdown().await?;
        return Ok(None);
    }
    sock.write_all(&[0x05, 0x02]).await?;
    sock.read_exact(&mut b2).await?;
    let (auth_ver, ulen) = (b2[0], b2[1] as usize);
    let mut user = vec![0u8; ulen];
    sock.read_exact(&mut user).await?;
    let mut plen = [0u8; 1];
    sock.read_exact(&mut plen).await?;
    let mut pass = vec![0u8; plen[0] as usize];
    sock.read_exact(&mut pass).await?;
    let user = String::from_utf8_lossy(&user).into_owned();
    let same = pass.len() == secret.len()
        && pass
            .iter()
            .zip(secret.as_bytes())
            .fold(0u8, |a, (x, y)| a | (x ^ y))
            == 0;
    if auth_ver != 0x01 || user.is_empty() || !same {
        sock.write_all(&[0x01, 0x01]).await?;
        sock.shutdown().await?;
        return Ok(None);
    }
    sock.write_all(&[0x01, 0x00]).await?;
    let mut req = [0u8; 4];
    sock.read_exact(&mut req).await?;
    if req[0] != 0x05 {
        return Ok(None);
    }
    let host = match req[3] {
        0x01 => {
            let mut a = [0u8; 4];
            sock.read_exact(&mut a).await?;
            Some(a.iter().map(u8::to_string).collect::<Vec<_>>().join("."))
        }
        0x03 => {
            let mut l = [0u8; 1];
            sock.read_exact(&mut l).await?;
            if l[0] == 0 {
                None
            } else {
                let mut h = vec![0u8; l[0] as usize];
                sock.read_exact(&mut h).await?;
                Some(String::from_utf8_lossy(&h).into_owned())
            }
        }
        0x04 => {
            let mut a = [0u8; 16];
            sock.read_exact(&mut a).await?;
            Some(
                a.chunks(2)
                    .map(|c| format!("{:x}", u16::from_be_bytes([c[0], c[1]])))
                    .collect::<Vec<_>>()
                    .join(":"),
            )
        }
        _ => None,
    };
    let mut p = [0u8; 2];
    sock.read_exact(&mut p).await?;
    let port = u16::from_be_bytes(p);
    if req[1] != 0x01 {
        sock.write_all(&reply_bytes(REPLY_CMD_UNSUPPORTED)).await?;
        sock.shutdown().await?;
        return Ok(None);
    }
    let Some(host) = host else {
        sock.write_all(&reply_bytes(REPLY_ATYP_UNSUPPORTED)).await?;
        sock.shutdown().await?;
        return Ok(None);
    };
    Ok(Some((user, host, port)))
}
