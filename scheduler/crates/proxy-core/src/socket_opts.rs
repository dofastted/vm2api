use crate::config::unmap_ip;
use crate::error::ProxyError;
use socket2::{Domain, Protocol, SockAddr, SockRef, Socket, TcpKeepalive, Type};
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;
use tokio::net::{TcpSocket, TcpStream};

/// Match Go `worker/internal/proxy/keepalive.go`: 15s idle, 15s interval, 3 probes.
/// Prevents ~15m residential NAT idle timeout from silently killing long streams.
pub fn apply_tcp_keepalive(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    let sock = SockRef::from(stream);
    let ka = TcpKeepalive::new()
        .with_time(Duration::from_secs(15))
        .with_interval(Duration::from_secs(15));
    let _ = sock.set_tcp_keepalive(&ka);
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let cnt: libc::c_int = 3;
        // SAFETY: valid borrowed socket fd and `cnt` lives across setsockopt.
        unsafe {
            let _ = libc::setsockopt(
                stream.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_KEEPCNT,
                (&raw const cnt).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
}

/// Enable `IP_BIND_ADDRESS_NO_PORT` on Linux when binding an explicit source IP,
/// allowing the kernel to reuse ephemeral ports across distinct 4-tuples.
#[cfg(target_os = "linux")]
fn enable_bind_address_no_port(sock: &Socket) {
    use std::os::fd::AsRawFd;
    const IP_BIND_ADDRESS_NO_PORT: libc::c_int = 24;
    let optval: libc::c_int = 1;
    // SAFETY: valid owned fd and `optval` lives across setsockopt.
    unsafe {
        let _ = libc::setsockopt(
            sock.as_raw_fd(),
            libc::IPPROTO_IP,
            IP_BIND_ADDRESS_NO_PORT,
            (&raw const optval).cast::<libc::c_void>(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

/// Dial an upstream TCP endpoint with optional `bind_ip` (setting
/// `IP_BIND_ADDRESS_NO_PORT` on Linux) and dial timeout.
pub async fn connect_tcp_addr(
    target: SocketAddr,
    bind_ip: Option<IpAddr>,
    timeout: Duration,
) -> Result<TcpStream, ProxyError> {
    let domain = match target {
        SocketAddr::V4(_) => Domain::IPV4,
        SocketAddr::V6(_) => Domain::IPV6,
    };
    let sock = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))
        .map_err(|e| ProxyError::DialTransport(format!("create tcp socket: {e}")))?;
    sock.set_nonblocking(true)
        .map_err(|e| ProxyError::DialTransport(format!("set nonblocking: {e}")))?;

    if let Some(ip) = bind_ip {
        let compatible = matches!(
            (ip, target),
            (IpAddr::V4(_), SocketAddr::V4(_)) | (IpAddr::V6(_), SocketAddr::V6(_))
        );
        if !compatible {
            return Err(ProxyError::DialTransport(format!(
                "bind_source_ip {ip} address family does not match upstream target {target}"
            )));
        }
        #[cfg(target_os = "linux")]
        enable_bind_address_no_port(&sock);
        sock.bind(&SockAddr::from(SocketAddr::new(ip, 0)))
            .map_err(|e| ProxyError::DialTransport(format!("bind source ip {ip}: {e}")))?;
    }

    let std_stream: std::net::TcpStream = sock.into();
    #[cfg(unix)]
    let tokio_sock = {
        use std::os::fd::{FromRawFd, IntoRawFd};
        // SAFETY: `std_stream` owns a valid non-blocking TCP socket fd; ownership moves cleanly.
        unsafe { TcpSocket::from_raw_fd(std_stream.into_raw_fd()) }
    };
    #[cfg(windows)]
    let tokio_sock = {
        use std::os::windows::io::{FromRawSocket, IntoRawSocket};
        // SAFETY: `std_stream` owns a valid non-blocking TCP socket; ownership moves cleanly.
        unsafe { TcpSocket::from_raw_socket(std_stream.into_raw_socket()) }
    };

    let stream = tokio::time::timeout(timeout, tokio_sock.connect(target))
        .await
        .map_err(|_| ProxyError::DialTimeout(format!("tcp connect {target} timed out")))?
        .map_err(|e| ProxyError::DialTransport(format!("tcp connect {target}: {e}")))?;

    apply_tcp_keepalive(&stream);
    Ok(stream)
}

/// Resolve the original pre-REDIRECT destination of a transparent TCP socket.
/// Supports both IPv4 (`SO_ORIGINAL_DST`, `SOL_IP=0, opt=80`) and IPv6
/// (`IP6T_SO_ORIGINAL_DST`, `SOL_IPV6=41, opt=80`), rejecting unspecified and
/// self-destined loopback connections.
#[cfg(target_os = "linux")]
pub fn original_dst(stream: &TcpStream) -> Result<SocketAddr, ProxyError> {
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::os::fd::AsRawFd;

    const SOL_IP: libc::c_int = 0;
    const SOL_IPV6: libc::c_int = 41;
    const SO_ORIGINAL_DST: libc::c_int = 80;
    const IP6T_SO_ORIGINAL_DST: libc::c_int = 80;

    let local = stream
        .local_addr()
        .map_err(|e| ProxyError::OriginalDst(format!("local_addr: {e}")))?;
    let fd = stream.as_raw_fd();

    let get_v4 = || -> Result<SocketAddr, std::io::Error> {
        let mut addr: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
        // SAFETY: valid socket fd and properly sized sockaddr_in buffer.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                SOL_IP,
                SO_ORIGINAL_DST,
                (&raw mut addr).cast::<libc::c_void>(),
                &raw mut len,
            )
        };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let ip = Ipv4Addr::from(u32::from_be(addr.sin_addr.s_addr));
        let port = u16::from_be(addr.sin_port);
        Ok(SocketAddr::new(IpAddr::V4(ip), port))
    };

    let get_v6 = || -> Result<SocketAddr, std::io::Error> {
        let mut addr: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t;
        // SAFETY: valid socket fd and properly sized sockaddr_in6 buffer.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                SOL_IPV6,
                IP6T_SO_ORIGINAL_DST,
                (&raw mut addr).cast::<libc::c_void>(),
                &raw mut len,
            )
        };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let ip = unmap_ip(IpAddr::V6(Ipv6Addr::from(addr.sin6_addr.s6_addr)));
        let port = u16::from_be(addr.sin6_port);
        Ok(SocketAddr::new(ip, port))
    };

    let dst = match local {
        SocketAddr::V4(_) => get_v4().map_err(|e| ProxyError::OriginalDst(e.to_string()))?,
        SocketAddr::V6(_) => match get_v6() {
            Ok(a) => a,
            Err(v6_err) => get_v4()
                .map_err(|v4_err| ProxyError::OriginalDst(format!("v6={v6_err}; v4={v4_err}")))?,
        },
    };

    validate_original_dst(dst, local)
}

#[cfg(not(target_os = "linux"))]
pub fn original_dst(_stream: &TcpStream) -> Result<SocketAddr, ProxyError> {
    Err(ProxyError::OriginalDst(
        "SO_ORIGINAL_DST is only supported on Linux".to_owned(),
    ))
}

/// Shared fail-closed validation for extracted original destination.
pub fn validate_original_dst(dst: SocketAddr, local: SocketAddr) -> Result<SocketAddr, ProxyError> {
    let dst_ip = unmap_ip(dst.ip());
    if dst_ip.is_unspecified() || dst.port() == 0 {
        return Err(ProxyError::OriginalDst(
            "empty original destination".to_owned(),
        ));
    }
    let local_norm = SocketAddr::new(unmap_ip(local.ip()), local.port());
    let dst_norm = SocketAddr::new(dst_ip, dst.port());
    if dst_norm == local_norm {
        return Err(ProxyError::SelfDestined {
            dest: dst_norm.to_string(),
        });
    }
    Ok(dst_norm)
}
