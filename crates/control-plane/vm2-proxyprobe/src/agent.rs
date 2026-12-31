use std::time::Duration;

use tokio::net::TcpStream;

use crate::handshake::{basic_token, find};
use crate::nodeio::{Dialer, NodeError, ReadOutcome, read_idle, write_all};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyUrl {
    pub kind: ProxyKind,
    pub host: String,
    pub port: u16,
    pub user: Option<String>,
    pub pass: Option<String>,
    pub raw_user: String,
    pub raw_pass: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyKind {
    Socks5,
    Socks5h,
    Http,
}

fn pct_decode(s: &str) -> String {
    vm2_slot::proxy_pool::decode_uri_component(s).unwrap_or_else(|| s.to_string())
}

impl ProxyUrl {
    pub fn parse(raw: &str) -> Option<Self> {
        let u = url::Url::parse(raw).ok()?;
        let kind = match u.scheme() {
            "socks5" => ProxyKind::Socks5,
            "socks5h" => ProxyKind::Socks5h,
            "http" | "https" => ProxyKind::Http,
            _ => return None,
        };
        let host = u
            .host_str()?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        let port = match (kind, u.port()) {
            (_, Some(p)) => p,
            (ProxyKind::Http, None) => {
                if u.scheme() == "https" {
                    443
                } else {
                    80
                }
            }
            (_, None) => 1080,
        };
        let raw_user = u.username().to_string();
        let raw_pass = u.password().unwrap_or("").to_string();
        Some(Self {
            kind,
            host,
            port,
            user: (!raw_user.is_empty()).then(|| pct_decode(&raw_user)),
            pass: u.password().map(pct_decode),
            raw_user,
            raw_pass,
        })
    }
}

pub mod socks_errors {
    pub const SOCKET_CLOSED: &str = "Socket closed";
    pub const TIMED_OUT: &str = "Proxy connection timed out";
    pub const BAD_VERSION: &str =
        "Received invalid Socks5 initial handshake (invalid socks version)";
    pub const NO_AUTH: &str =
        "Received invalid Socks5 initial handshake (no accepted authentication type)";
    pub const UNKNOWN_AUTH: &str =
        "Received invalid Socks5 initial handshake (unknown authentication type)";
    pub const AUTH_FAILED: &str = "Socks5 Authentication failed";
    pub const REJECTED: &str = "Socks5 proxy rejected connection";
}

pub fn socks5_response_name(code: u8) -> &'static str {
    match code {
        0 => "Granted",
        1 => "Failure",
        2 => "NotAllowed",
        3 => "NetworkUnreachable",
        4 => "HostUnreachable",
        5 => "ConnectionRefused",
        6 => "TTLExpired",
        7 => "CommandNotSupported",
        8 => "AddressNotSupported",
        _ => "undefined",
    }
}

pub async fn socks_connect(
    dialer: &dyn Dialer,
    proxy: &ProxyUrl,
    dest_host: &str,
    dest_port: u16,
    timeout: Option<Duration>,
) -> Result<TcpStream, NodeError> {
    let deadline = timeout.unwrap_or(Duration::from_millis(30_000));
    let run = async {
        let (mut s, _) = dialer.connect(&proxy.host, proxy.port).await?;
        let with_auth =
            proxy.user.is_some() || proxy.pass.as_deref().is_some_and(|p| !p.is_empty());
        let greeting: &[u8] = if with_auth {
            &[0x05, 0x02, 0x00, 0x02]
        } else {
            &[0x05, 0x01, 0x00]
        };
        write_all(&mut s, greeting).await?;
        let mut b2 = [0u8; 2];
        read_exact_socks(&mut s, &mut b2).await?;
        if b2[0] != 0x05 {
            return Err(socks_err(socks_errors::BAD_VERSION));
        }
        match b2[1] {
            0xff => return Err(socks_err(socks_errors::NO_AUTH)),
            0x00 => {}
            0x02 => {
                let u = proxy.user.clone().unwrap_or_default();
                let p = proxy.pass.clone().unwrap_or_default();
                let mut out = vec![0x01, u.len() as u8];
                out.extend_from_slice(u.as_bytes());
                out.push(p.len() as u8);
                out.extend_from_slice(p.as_bytes());
                write_all(&mut s, &out).await?;
                read_exact_socks(&mut s, &mut b2).await?;
                if b2[1] != 0x00 {
                    return Err(socks_err(socks_errors::AUTH_FAILED));
                }
            }
            _ => return Err(socks_err(socks_errors::UNKNOWN_AUTH)),
        }
        let mut req = vec![0x05, 0x01, 0x00];
        match dest_host.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V4(v4)) => {
                req.push(0x01);
                req.extend_from_slice(&v4.octets());
            }
            Ok(std::net::IpAddr::V6(v6)) => {
                req.push(0x04);
                req.extend_from_slice(&v6.octets());
            }
            Err(_) => {
                req.push(0x03);
                req.push(dest_host.len() as u8);
                req.extend_from_slice(dest_host.as_bytes());
            }
        }
        req.extend_from_slice(&dest_port.to_be_bytes());
        write_all(&mut s, &req).await?;
        let mut head = [0u8; 5];
        read_exact_socks(&mut s, &mut head).await?;
        if head[0] != 0x05 || head[1] != 0x00 {
            return Err(socks_err(&format!(
                "{} - {}",
                socks_errors::REJECTED,
                socks5_response_name(head[1])
            )));
        }
        let rest = match head[3] {
            0x01 => 10 - 5,
            0x03 => 7 + usize::from(head[4]) - 5,
            0x04 => 22 - 5,
            _ => 10 - 5,
        };
        let mut tail = vec![0u8; rest];
        read_exact_socks(&mut s, &mut tail).await?;
        Ok(s)
    };
    // SOCKS wrapper strips the underlying socket error code.
    match tokio::time::timeout(deadline, run).await {
        Err(_) => Err(socks_err(socks_errors::TIMED_OUT)),
        Ok(r) => r.map_err(|e| socks_err(&e.message)),
    }
}

fn socks_err(msg: &str) -> NodeError {
    NodeError::new("", msg)
}

async fn read_exact_socks(s: &mut TcpStream, buf: &mut [u8]) -> Result<(), NodeError> {
    use tokio::io::AsyncReadExt;
    let mut got = 0;
    while got < buf.len() {
        match s.read(&mut buf[got..]).await {
            Ok(0) => return Err(socks_err(socks_errors::SOCKET_CLOSED)),
            Ok(n) => got += n,
            Err(e) => {
                let n = crate::nodeio::io_error("read", &e);
                return Err(NodeError::new(&n.code, n.message));
            }
        }
    }
    Ok(())
}

pub async fn http_connect(
    dialer: &dyn Dialer,
    proxy: &ProxyUrl,
    dest_host: &str,
    dest_port: u16,
) -> Result<TcpStream, HttpTunnelError> {
    let (mut s, _) = dialer
        .connect(&proxy.host, proxy.port)
        .await
        .map_err(HttpTunnelError::Io)?;
    let host = if dest_host.contains(':') {
        format!("[{dest_host}]")
    } else {
        dest_host.to_string()
    };
    let mut payload = format!("CONNECT {host}:{dest_port} HTTP/1.1\r\n");
    if !proxy.raw_user.is_empty() || !proxy.raw_pass.is_empty() {
        let auth = format!(
            "{}:{}",
            pct_decode(&proxy.raw_user),
            pct_decode(&proxy.raw_pass)
        );
        let (u, p) = auth.split_once(':').unwrap_or((&auth, ""));
        payload.push_str(&format!(
            "Proxy-Authorization: Basic {}\r\n",
            basic_token(u, p)
        ));
    }
    payload.push_str(&format!("Host: {host}:{dest_port}\r\n"));
    payload.push_str("Proxy-Connection: close\r\n");
    write_all(&mut s, format!("{payload}\r\n").as_bytes())
        .await
        .map_err(HttpTunnelError::Io)?;
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 8192];
    loop {
        match read_idle(&mut s, &mut chunk, Duration::from_secs(3600)).await {
            ReadOutcome::Data(n) => buf.extend_from_slice(&chunk[..n]),
            ReadOutcome::Closed | ReadOutcome::Timeout => {
                return Err(HttpTunnelError::Io(NodeError::new(
                    "",
                    "Proxy connection ended before receiving CONNECT response",
                )));
            }
            ReadOutcome::Error(e) => return Err(HttpTunnelError::Io(e)),
        }
        if let Some(end) = find(&buf, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).into_owned();
            let first = head.split("\r\n").next().unwrap_or("");
            let code: u16 = first
                .split(' ')
                .nth(1)
                .and_then(|c| c.parse().ok())
                .unwrap_or(0);
            if code == 200 {
                return Ok(s);
            }
            return Err(HttpTunnelError::Status(code));
        }
    }
}

#[derive(Debug)]
pub enum HttpTunnelError {
    Io(NodeError),
    Status(u16),
}
