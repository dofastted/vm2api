use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use proxy_core::config::{EntityKind, ParsedProxyUrl, PinMode};
use proxy_core::dns::{
    DNS_RCODE_FORMERR, DNS_RCODE_NOERROR, DNS_RCODE_NXDOMAIN, DNS_RCODE_SERVFAIL, DNS_TYPE_A,
    DNS_TYPE_CNAME, DNS_TYPE_OPT, DNS_TYPE_SOA, encode_dns_name, parse_dns_message,
};
use proxy_core::socket_opts::validate_original_dst;
use proxy_core::{
    AdmissionPermit, BufferPool, Clock, Config, DnsCache, DomainTable, EngineOptions, ExitFsm,
    ExitHealthState, FailureKind, FleetCircuitBreaker, FsmConfig, MAX_CONNECT_HEAD_BYTES,
    ManualClock, OAUTH_BLOCK_BANNER, ProbeConfig, ProbeEligibility, ProbeRequest, ProxyDialer,
    ProxyEngine, ProxyError, Route, RouteDeltaRequest, RouteRemoveSelector, forward_tcp_direct,
    load_snapshot, run_probe_pass, start_data_plane,
};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

// ---------- Test helpers (loopback mocks) ----------

async fn spawn_echo_server() -> SocketAddr {
    let ln = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut c, _)) = ln.accept().await {
            tokio::spawn(async move {
                let (mut r, mut w) = c.split();
                let _ = tokio::io::copy(&mut r, &mut w).await;
            });
        }
    });
    addr
}

async fn spawn_mock_socks5(
    required_auth: Option<(String, String)>,
    hits: Arc<AtomicUsize>,
    seen_targets: Option<Arc<parking_lot::Mutex<Vec<String>>>>,
    override_connect: Option<SocketAddr>,
) -> SocketAddr {
    let ln = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = ln.accept().await {
            let auth = required_auth.clone();
            let hits_c = Arc::clone(&hits);
            let seen_c = seen_targets.clone();
            tokio::spawn(async move {
                hits_c.fetch_add(1, Ordering::Relaxed);
                let mut hdr = [0u8; 2];
                if client.read_exact(&mut hdr).await.is_err() || hdr[0] != 0x05 {
                    return;
                }
                let mut methods = vec![0u8; usize::from(hdr[1])];
                if client.read_exact(&mut methods).await.is_err() {
                    return;
                }
                if let Some((want_u, want_p)) = auth {
                    if !methods.contains(&0x02) {
                        let _ = client.write_all(&[0x05, 0xff]).await;
                        return;
                    }
                    let _ = client.write_all(&[0x05, 0x02]).await;
                    let mut vh = [0u8; 2];
                    if client.read_exact(&mut vh).await.is_err() {
                        return;
                    }
                    let mut u = vec![0u8; usize::from(vh[1])];
                    if client.read_exact(&mut u).await.is_err() {
                        return;
                    }
                    let mut pl = [0u8; 1];
                    if client.read_exact(&mut pl).await.is_err() {
                        return;
                    }
                    let mut p = vec![0u8; usize::from(pl[0])];
                    if client.read_exact(&mut p).await.is_err() {
                        return;
                    }
                    if u != want_u.as_bytes() || p != want_p.as_bytes() {
                        let _ = client.write_all(&[0x01, 0x01]).await;
                        return;
                    }
                    let _ = client.write_all(&[0x01, 0x00]).await;
                } else {
                    let _ = client.write_all(&[0x05, 0x00]).await;
                }

                let mut req = [0u8; 4];
                if client.read_exact(&mut req).await.is_err() {
                    return;
                }
                let host = match req[3] {
                    0x01 => {
                        let mut b = [0u8; 4];
                        if client.read_exact(&mut b).await.is_err() {
                            return;
                        }
                        Ipv4Addr::from(b).to_string()
                    }
                    0x04 => {
                        let mut b = [0u8; 16];
                        if client.read_exact(&mut b).await.is_err() {
                            return;
                        }
                        Ipv6Addr::from(b).to_string()
                    }
                    0x03 => {
                        let mut l = [0u8; 1];
                        if client.read_exact(&mut l).await.is_err() {
                            return;
                        }
                        let mut b = vec![0u8; usize::from(l[0])];
                        if client.read_exact(&mut b).await.is_err() {
                            return;
                        }
                        String::from_utf8_lossy(&b).into_owned()
                    }
                    _ => return,
                };
                let mut pb = [0u8; 2];
                if client.read_exact(&mut pb).await.is_err() {
                    return;
                }
                let port = u16::from_be_bytes(pb);
                let target_str = if host.contains(':') {
                    format!("[{host}]:{port}")
                } else {
                    format!("{host}:{port}")
                };
                if let Some(seen) = seen_c {
                    seen.lock().push(target_str.clone());
                }
                let dial_target = match override_connect {
                    Some(o) => o.to_string(),
                    None => target_str,
                };
                match TcpStream::connect(&dial_target).await {
                    Ok(mut up) => {
                        let _ = client
                            .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 1])
                            .await;
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut up).await;
                    }
                    Err(_) => {
                        let _ = client
                            .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                            .await;
                    }
                }
            });
        }
    });
    addr
}

async fn spawn_mock_http_connect(
    response_bytes: Vec<u8>,
    hits: Arc<AtomicUsize>,
    seen_heads: Option<Arc<parking_lot::Mutex<Vec<String>>>>,
    echo_after: bool,
) -> SocketAddr {
    let ln = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut c, _)) = ln.accept().await {
            let resp = response_bytes.clone();
            let hits_c = Arc::clone(&hits);
            let seen_c = seen_heads.clone();
            tokio::spawn(async move {
                hits_c.fetch_add(1, Ordering::Relaxed);
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                loop {
                    let Ok(n) = c.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                if let Some(seen) = seen_c {
                    seen.lock().push(String::from_utf8_lossy(&buf).into_owned());
                }
                let _ = c.write_all(&resp).await;
                if echo_after {
                    let (mut r, mut w) = c.split();
                    let _ = tokio::io::copy(&mut r, &mut w).await;
                }
            });
        }
    });
    addr
}

async fn tcp_pair() -> (TcpStream, TcpStream) {
    let ln = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let (client, server) = tokio::join!(TcpStream::connect(addr), ln.accept());
    (client.unwrap(), server.unwrap().0)
}

fn build_dns_query(id: u16, questions: &[(&str, u16)], cd: bool, with_opt: bool) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&id.to_be_bytes());
    let mut flags: u16 = 0x0100; // RD=1
    if cd {
        flags |= 0x0010;
    }
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(&(questions.len() as u16).to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&(u16::from(with_opt)).to_be_bytes());
    for (name, qtype) in questions {
        encode_dns_name(name, &mut out).unwrap();
        out.extend_from_slice(&qtype.to_be_bytes());
        out.extend_from_slice(&1u16.to_be_bytes()); // IN
    }
    if with_opt {
        out.push(0); // root
        out.extend_from_slice(&DNS_TYPE_OPT.to_be_bytes());
        out.extend_from_slice(&1232u16.to_be_bytes());
        out.extend_from_slice(&0x0000_8000u32.to_be_bytes()); // DO bit
        out.extend_from_slice(&0u16.to_be_bytes());
    }
    out
}

fn build_dns_a_reply(id: u16, qname: &str, ip: Ipv4Addr, ttl: u32) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&0x8180u16.to_be_bytes()); // QR=1, RD=1, RA=1, NOERROR
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    encode_dns_name(qname, &mut out).unwrap();
    out.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    encode_dns_name(qname, &mut out).unwrap();
    out.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&ttl.to_be_bytes());
    out.extend_from_slice(&4u16.to_be_bytes());
    out.extend_from_slice(&ip.octets());
    out
}

fn build_dns_cname_a_reply(id: u16, qname: &str, cname: &str, ip: Ipv4Addr, ttl: u32) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&0x8180u16.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&2u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    encode_dns_name(qname, &mut out).unwrap();
    out.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    // CNAME answer
    encode_dns_name(qname, &mut out).unwrap();
    out.extend_from_slice(&DNS_TYPE_CNAME.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&ttl.to_be_bytes());
    let mut cname_wire = Vec::new();
    encode_dns_name(cname, &mut cname_wire).unwrap();
    out.extend_from_slice(&(cname_wire.len() as u16).to_be_bytes());
    out.extend_from_slice(&cname_wire);
    // A answer
    encode_dns_name(cname, &mut out).unwrap();
    out.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&ttl.to_be_bytes());
    out.extend_from_slice(&4u16.to_be_bytes());
    out.extend_from_slice(&ip.octets());
    out
}

fn build_dns_nxdomain_soa(id: u16, qname: &str, rr_ttl: u32, soa_min: u32) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&(0x8180u16 | u16::from(DNS_RCODE_NXDOMAIN)).to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    encode_dns_name(qname, &mut out).unwrap();
    out.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    encode_dns_name("example.com.", &mut out).unwrap();
    out.extend_from_slice(&DNS_TYPE_SOA.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&rr_ttl.to_be_bytes());
    let mut rdata = Vec::new();
    encode_dns_name("ns1.example.com.", &mut rdata).unwrap();
    encode_dns_name("hostmaster.example.com.", &mut rdata).unwrap();
    rdata.extend_from_slice(&1u32.to_be_bytes()); // serial
    rdata.extend_from_slice(&300u32.to_be_bytes()); // refresh
    rdata.extend_from_slice(&60u32.to_be_bytes()); // retry
    rdata.extend_from_slice(&3600u32.to_be_bytes()); // expire
    rdata.extend_from_slice(&soa_min.to_be_bytes()); // minimum
    out.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
    out.extend_from_slice(&rdata);
    out
}

async fn spawn_mock_dns_tcp(
    answer_ip: Ipv4Addr,
    ttl: u32,
    delay: Duration,
    hits: Arc<AtomicUsize>,
) -> SocketAddr {
    let ln = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut c, _)) = ln.accept().await {
            let hits_c = Arc::clone(&hits);
            tokio::spawn(async move {
                let mut hdr = [0u8; 2];
                if c.read_exact(&mut hdr).await.is_err() {
                    return;
                }
                let sz = usize::from(u16::from_be_bytes(hdr));
                let mut q = vec![0u8; sz];
                if c.read_exact(&mut q).await.is_err() {
                    return;
                }
                hits_c.fetch_add(1, Ordering::Relaxed);
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let parsed = parse_dns_message(&q).unwrap();
                let qname = &parsed.questions[0].name_lower;
                let reply = build_dns_a_reply(parsed.header.id, qname, answer_ip, ttl);
                let mut frame = Vec::with_capacity(2 + reply.len());
                frame.extend_from_slice(&(reply.len() as u16).to_be_bytes());
                frame.extend_from_slice(&reply);
                let _ = c.write_all(&frame).await;
            });
        }
    });
    addr
}

/// A loopback port that refuses connections while the returned socket lives: bound, never
/// listening. A port that was only released can be handed to another test's mock.
fn refusing_port() -> (socket2::Socket, SocketAddr) {
    let sock = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    sock.bind(&SocketAddr::from((Ipv4Addr::LOCALHOST, 0)).into())
        .unwrap();
    let addr = sock.local_addr().unwrap().as_socket().unwrap();
    (sock, addr)
}

// ---------- 1. Config compatibility & ExitState deduplication ----------

#[test]
fn config_compat_unknown_fields_and_aliases() {
    // Go egress.json format + unknown future rolling-upgrade field.
    let go_json = r#"{
        "proxy_id": "px-go-1",
        "proxy_url": "socks5h://u:s3cr3t@10.1.2.3:1080",
        "listen_tcp": "127.0.0.1:15001",
        "listen_dns": "127.0.0.1:15053",
        "dns_upstream": "https://1.1.1.1/dns-query, 8.8.8.8:53",
        "dns_empty_types": [64, 65],
        "domain_forward": true,
        "future_unknown_field_v99": { "nested": [1, 2, 3] }
    }"#;
    let cfg: Config = serde_json::from_str(go_json).expect("must ignore unknown fields");
    assert_eq!(cfg.proxy_id, "px-go-1");
    assert_eq!(cfg.listen_tcp, "127.0.0.1:15001");
    assert_eq!(cfg.listen_dns, "127.0.0.1:15053");
    assert_eq!(
        cfg.resolved_dns_upstreams(),
        vec!["https://1.1.1.1/dns-query", "8.8.8.8:53"]
    );
    assert_eq!(cfg.dns_empty_types, vec![64, 65]);
    assert!(cfg.domain_forward);

    // Alias fields (`listen`, `dns_listen`, `dns_upstreams`) + multi-entity route metadata.
    let ext_json = r#"{
        "listen": "127.0.0.1:16001",
        "dns_listen": "127.0.0.1:16053",
        "dns_upstreams": ["9.9.9.9:53"],
        "routes": [{
            "vm_ip": "10.88.0.2",
            "proxy_url": "http://10.9.0.1",
            "proxy_id": "exit-a",
            "entity_id": "codex-42",
            "entity_kind": "codex",
            "tenant_id": "tenant-7",
            "tls_probe_required": true,
            "pin_mode": "sticky_on_new"
        }]
    }"#;
    let cfg2: Config = serde_json::from_str(ext_json).unwrap();
    assert_eq!(cfg2.listen_tcp, "127.0.0.1:16001");
    assert_eq!(cfg2.listen_dns, "127.0.0.1:16053");
    assert_eq!(cfg2.resolved_dns_upstreams(), vec!["9.9.9.9:53"]);
    assert_eq!(cfg2.routes[0].entity_kind, Some(EntityKind::Codex));
    assert_eq!(cfg2.routes[0].pin_mode, PinMode::StickyOnNew);
    assert!(cfg2.routes[0].tls_probe_required);

    // HTTP default port 80, rejects https:// and passwords redacted.
    let p = ParsedProxyUrl::parse("http://us%3Aer:s3cr3t@PROXY.EXAMPLE").unwrap();
    assert_eq!(p.address, "proxy.example:80");
    assert_eq!(p.username, "us:er");
    assert_eq!(p.password, "s3cr3t");
    assert!(!p.redacted_url.contains("s3cr3t"));
    assert!(ParsedProxyUrl::parse("https://proxy.example:443").is_err());
    assert!(ParsedProxyUrl::parse("socks5h://proxy.example").is_err());
}

#[test]
fn exit_state_deduplicates_shared_proxy_url_and_rejects_conflicting_proxy_id() {
    let cfg = Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        routes: vec![
            Route {
                vm_ip: "10.0.0.1".to_owned(),
                proxy_url: "socks5h://user:pw@198.51.100.10:1080".to_owned(),
                ..Default::default()
            },
            Route {
                vm_ip: "10.0.0.2".to_owned(),
                proxy_url: "socks5h://user:pw@198.51.100.10:1080".to_owned(),
                ..Default::default()
            },
            Route {
                vm_ip: "10.0.0.3".to_owned(),
                proxy_url: "socks5h://user:pw@198.51.100.11:1080".to_owned(),
                proxy_id: Some("exit-b".to_owned()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let engine = ProxyEngine::new(cfg).unwrap();
    let snap = engine.snapshot();
    assert_eq!(
        snap.exits.len(),
        2,
        "3 routes on 2 proxies must share 2 ExitStates"
    );
    let e1 = snap.route_for_ip("10.0.0.1".parse().unwrap()).unwrap().exit;
    let e2 = snap.route_for_ip("10.0.0.2".parse().unwrap()).unwrap().exit;
    assert!(Arc::ptr_eq(&e1, &e2));
    assert!(!e1.redacted_url.contains("pw"));

    // Conflicting proxy_url under same proxy_id fails closed.
    let bad = Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        routes: vec![
            Route {
                vm_ip: "10.0.0.1".to_owned(),
                proxy_url: "socks5h://198.51.100.10:1080".to_owned(),
                proxy_id: Some("dup-id".to_owned()),
                ..Default::default()
            },
            Route {
                vm_ip: "10.0.0.2".to_owned(),
                proxy_url: "socks5h://198.51.100.11:1080".to_owned(),
                proxy_id: Some("dup-id".to_owned()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    assert!(ProxyEngine::new(bad).is_err());
}

// ---------- 2. Upstream SOCKS5 & buffered HTTP CONNECT + retry redlines ----------

#[tokio::test]
async fn socks5_auth_and_domain_forwarding_plus_zero_retry_on_auth_fail() {
    let echo = spawn_echo_server().await;
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let socks = spawn_mock_socks5(
        Some(("alice".to_owned(), "s3cr3t".to_owned())),
        Arc::clone(&hits),
        Some(Arc::clone(&seen)),
        Some(echo),
    )
    .await;

    let dialer = ProxyDialer::new(
        &format!("socks5h://alice:s3cr3t@{socks}"),
        Duration::from_secs(2),
        None,
        false,
    )
    .unwrap();
    let mut tunnel = dialer
        .dial("api.anthropic.com:443", None, None)
        .await
        .unwrap();
    tunnel.write_all(b"hello-socks5").await.unwrap();
    let mut got = [0u8; 12];
    tunnel.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"hello-socks5");
    assert_eq!(seen.lock().as_slice(), &["api.anthropic.com:443"]);

    // Wrong password -> AuthFailed with strictly 0 retries (exactly 1 hit).
    hits.store(0, Ordering::Relaxed);
    let bad_dialer = ProxyDialer::new(
        &format!("socks5h://alice:WRONG@{socks}"),
        Duration::from_secs(2),
        None,
        false,
    )
    .unwrap();
    let err = bad_dialer
        .dial("api.anthropic.com:443", None, None)
        .await
        .unwrap_err();
    assert!(err.is_auth_failure(), "got {err:?}");
    assert_eq!(
        hits.load(Ordering::Relaxed),
        1,
        "SOCKS5 auth fail must do 0 retries"
    );

    // No credentials when proxy demands 0x02 -> proxy returns 0xff -> AuthFailed, 0 retries.
    hits.store(0, Ordering::Relaxed);
    let noauth = ProxyDialer::new(
        &format!("socks5h://{socks}"),
        Duration::from_secs(2),
        None,
        false,
    )
    .unwrap();
    let err2 = noauth
        .dial("api.anthropic.com:443", None, None)
        .await
        .unwrap_err();
    assert!(err2.is_auth_failure(), "got {err2:?}");
    assert_eq!(hits.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn dialer_single_violation_target_safety_checks() {
    let dialer = ProxyDialer::new(
        "socks5h://198.51.100.1:1080",
        Duration::from_secs(1),
        None,
        false,
    )
    .unwrap();
    // Self-destined (same host:port as proxy)
    assert!(matches!(
        dialer.dial("198.51.100.1:1080", None, None).await,
        Err(ProxyError::SelfDestined { .. })
    ));
    // Unspecified IPv4 & IPv6
    assert!(matches!(
        dialer.dial("0.0.0.0:443", None, None).await,
        Err(ProxyError::InvalidTarget(_))
    ));
    assert!(matches!(
        dialer.dial("[::]:443", None, None).await,
        Err(ProxyError::InvalidTarget(_))
    ));
    // Loopback rejected when allow_loopback_targets=false
    assert!(matches!(
        dialer.dial("127.0.0.1:443", None, None).await,
        Err(ProxyError::InvalidTarget(_))
    ));
    assert!(matches!(
        dialer.dial("[::1]:443", None, None).await,
        Err(ProxyError::InvalidTarget(_))
    ));
    assert!(matches!(
        dialer.dial("localhost:443", None, None).await,
        Err(ProxyError::InvalidTarget(_))
    ));
    // CRLF header injection rejected
    assert!(matches!(
        dialer
            .dial("example.com:443\r\nX-Injected: 1", None, None)
            .await,
        Err(ProxyError::InvalidTarget(_))
    ));
}

#[tokio::test]
async fn http_connect_buffered_preserves_early_bytes_rejects_over_16k_and_407_zero_retry() {
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let proxy = spawn_mock_http_connect(
        b"HTTP/1.1 200 Connection established\r\nX-Hop: 1\r\n\r\nearly".to_vec(),
        Arc::clone(&hits),
        Some(Arc::clone(&seen)),
        true,
    )
    .await;

    let dialer = ProxyDialer::new(
        &format!("http://us%3Aer:p%40ss@{proxy}"),
        Duration::from_secs(2),
        None,
        false,
    )
    .unwrap();
    let mut tunnel = dialer
        .dial("api.anthropic.com:443", None, None)
        .await
        .unwrap();
    let want_auth = format!(
        "Proxy-Authorization: Basic {}",
        BASE64_STD.encode(b"us:er:p@ss")
    );
    assert!(seen.lock()[0].contains(&want_auth));

    let mut early = [0u8; 5];
    tunnel.read_exact(&mut early).await.unwrap();
    assert_eq!(
        &early, b"early",
        "buffered CONNECT must preserve early tunnel bytes"
    );
    tunnel.write_all(b"ping").await.unwrap();
    let mut pong = [0u8; 4];
    tunnel.read_exact(&mut pong).await.unwrap();
    assert_eq!(&pong, b"ping");

    // > 16 KiB HTTP CONNECT head must be rejected.
    let mut huge = b"HTTP/1.1 200 OK\r\nX-Pad: ".to_vec();
    huge.extend(std::iter::repeat_n(b'A', MAX_CONNECT_HEAD_BYTES + 64));
    huge.extend_from_slice(b"\r\n\r\n");
    let huge_hits = Arc::new(AtomicUsize::new(0));
    let huge_proxy = spawn_mock_http_connect(huge, Arc::clone(&huge_hits), None, false).await;
    let d_huge = ProxyDialer::new(
        &format!("http://{huge_proxy}"),
        Duration::from_secs(2),
        None,
        false,
    )
    .unwrap();
    let err = d_huge
        .dial("example.com:443", None, None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("16 KiB"), "got {err}");
    assert_eq!(
        huge_hits.load(Ordering::Relaxed),
        1,
        "post-write error must do 0 retries"
    );

    // 407 Proxy Authentication Required -> strictly 0 retries.
    let auth_hits = Arc::new(AtomicUsize::new(0));
    let auth_proxy = spawn_mock_http_connect(
        b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n".to_vec(),
        Arc::clone(&auth_hits),
        None,
        false,
    )
    .await;
    let d_407 = ProxyDialer::new(
        &format!("http://{auth_proxy}"),
        Duration::from_secs(2),
        None,
        false,
    )
    .unwrap();
    let metrics = proxy_core::ProxyMetrics::default();
    let err407 = d_407
        .dial("example.com:443", None, Some(&metrics))
        .await
        .unwrap_err();
    assert!(err407.is_auth_failure());
    assert_eq!(
        auth_hits.load(Ordering::Relaxed),
        1,
        "407 must do 0 retries"
    );
    assert_eq!(metrics.dial_retries.load(Ordering::Relaxed), 0);
    assert_eq!(metrics.dial_auth_failed.load(Ordering::Relaxed), 1);

    // Non-HTTP first byte rejected immediately.
    let bin_proxy = spawn_mock_http_connect(
        b"\x05\x00".to_vec(),
        Arc::new(AtomicUsize::new(0)),
        None,
        false,
    )
    .await;
    let d_bin = ProxyDialer::new(
        &format!("http://{bin_proxy}"),
        Duration::from_secs(2),
        None,
        false,
    )
    .unwrap();
    let err_bin = d_bin.dial("example.com:443", None, None).await.unwrap_err();
    assert!(
        err_bin.to_string().contains("not an HTTP proxy"),
        "got {err_bin}"
    );
}

#[tokio::test]
async fn pre_connect_zero_byte_transport_error_retries_at_most_once() {
    // ECONNREFUSED before any bytes are sent.
    let (_held, closed_port) = refusing_port();

    let dialer = ProxyDialer::new(
        &format!("socks5h://{closed_port}"),
        Duration::from_secs(2),
        None,
        false,
    )
    .unwrap();
    let metrics = proxy_core::ProxyMetrics::default();
    let err = dialer
        .dial("example.com:443", None, Some(&metrics))
        .await
        .unwrap_err();
    assert!(matches!(err, ProxyError::DialTransport(_)), "got {err:?}");
    assert_eq!(metrics.dial_attempts.load(Ordering::Relaxed), 2);
    assert_eq!(metrics.dial_retries.load(Ordering::Relaxed), 1);
}

// ---------- 3. CRAG KIN-BLOCK\n OAuth interception & fail-closed routing ----------

#[tokio::test]
async fn oauth_kin_block_drops_443_without_dialing_and_replays_normal_tls() {
    assert_ne!(
        OAUTH_BLOCK_BANNER[0], 0x16,
        "must not collide with TLS record"
    );
    let echo = spawn_echo_server().await;
    let hits = Arc::new(AtomicUsize::new(0));
    let socks = spawn_mock_socks5(None, Arc::clone(&hits), None, Some(echo)).await;

    let engine = ProxyEngine::new(Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        proxy_url: format!("socks5h://{socks}"),
        oauth_block_sniff_ms: 100,
        ..Default::default()
    })
    .unwrap();

    // Case 1 (single-violation fail-closed): TCP/443 with `KIN-BLOCK\n` MUST NOT dial upstream.
    let (mut client, server) = tcp_pair().await;
    let eng1 = Arc::clone(&engine);
    let task = tokio::spawn(async move {
        forward_tcp_direct(
            &eng1,
            server,
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            "203.0.113.10:443",
        )
        .await
    });
    client.write_all(OAUTH_BLOCK_BANNER).await.unwrap();
    let err = task.await.unwrap().unwrap_err();
    assert_eq!(err.class(), "oauth_token_blocked");
    assert_eq!(
        hits.load(Ordering::Relaxed),
        0,
        "KIN-BLOCK must never dial upstream"
    );

    // Case 2: Ordinary TLS ClientHello on TCP/443 is replayed intact.
    let (mut client2, server2) = tcp_pair().await;
    let eng2 = Arc::clone(&engine);
    let task2 = tokio::spawn(async move {
        forward_tcp_direct(
            &eng2,
            server2,
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            "203.0.113.10:443",
        )
        .await
    });
    let tls_hello = [0x16u8, 0x03, 0x01, 0x00, 0x05, 0xaa, 0xbb];
    client2.write_all(&tls_hello).await.unwrap();
    let mut echoed = [0u8; 7];
    client2.read_exact(&mut echoed).await.unwrap();
    assert_eq!(echoed, tls_hello);
    drop(client2);
    let _ = task2.await.unwrap();
    assert_eq!(hits.load(Ordering::Relaxed), 1);

    // Case 3: Non-443 port ignores KIN-BLOCK\n and forwards verbatim.
    let (mut client3, server3) = tcp_pair().await;
    let eng3 = Arc::clone(&engine);
    let task3 = tokio::spawn(async move {
        forward_tcp_direct(
            &eng3,
            server3,
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            "203.0.113.10:80",
        )
        .await
    });
    client3.write_all(OAUTH_BLOCK_BANNER).await.unwrap();
    let mut got3 = vec![0u8; OAUTH_BLOCK_BANNER.len()];
    client3.read_exact(&mut got3).await.unwrap();
    assert_eq!(got3.as_slice(), OAUTH_BLOCK_BANNER);
    drop(client3);
    let _ = task3.await.unwrap();
    assert_eq!(hits.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn fail_closed_no_default_exit_unknown_vm_ip_rejected() {
    let echo = spawn_echo_server().await;
    let hits = Arc::new(AtomicUsize::new(0));
    let socks = spawn_mock_socks5(None, Arc::clone(&hits), None, Some(echo)).await;

    // Even when `proxy_url` is populated alongside `routes`, multi-route mode MUST
    // have NO default exit and refuse any unknown source `vm_ip`.
    let engine = ProxyEngine::new(Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        proxy_url: format!("socks5h://{socks}"),
        routes: vec![Route {
            vm_ip: "10.10.0.1".to_owned(),
            proxy_url: format!("socks5h://{socks}"),
            proxy_id: Some("exit-1".to_owned()),
            ..Default::default()
        }],
        ..Default::default()
    })
    .unwrap();
    assert!(engine.snapshot().default_exit.is_none());

    let (_c, s) = tcp_pair().await;
    let err = forward_tcp_direct(
        &engine,
        s,
        IpAddr::V4(Ipv4Addr::new(10, 10, 0, 99)),
        "203.0.113.10:80",
    )
    .await
    .unwrap_err();
    assert_eq!(err.class(), "no_route");
    assert_eq!(
        hits.load(Ordering::Relaxed),
        0,
        "unknown source must never dial upstream"
    );

    // IPv4-mapped IPv6 peer (`::ffff:10.10.0.1`) matches plain `10.10.0.1`.
    let (mut c_ok, s_ok) = tcp_pair().await;
    let mapped = IpAddr::V6(Ipv4Addr::new(10, 10, 0, 1).to_ipv6_mapped());
    let eng_c = Arc::clone(&engine);
    let t =
        tokio::spawn(
            async move { forward_tcp_direct(&eng_c, s_ok, mapped, "203.0.113.10:80").await },
        );
    c_ok.write_all(b"ok").await.unwrap();
    let mut b = [0u8; 2];
    c_ok.read_exact(&mut b).await.unwrap();
    assert_eq!(&b, b"ok");
    drop(c_ok);
    let _ = t.await.unwrap();
    assert_eq!(hits.load(Ordering::Relaxed), 1);

    // DNS query from unknown VM IP also fails closed.
    let q = build_dns_query(0x1111, &[("example.com.", DNS_TYPE_A)], false, false);
    let dns_err = engine
        .resolve_dns(&q, Some(IpAddr::V4(Ipv4Addr::new(10, 10, 0, 99))))
        .await
        .unwrap_err();
    assert_eq!(dns_err.class(), "no_route");
}

#[test]
fn validate_original_dst_rejects_self_destined_and_unspecified() {
    let local: SocketAddr = "127.0.0.1:15001".parse().unwrap();
    assert!(matches!(
        validate_original_dst("127.0.0.1:15001".parse().unwrap(), local),
        Err(ProxyError::SelfDestined { .. })
    ));
    assert!(matches!(
        validate_original_dst("[::ffff:127.0.0.1]:15001".parse().unwrap(), local),
        Err(ProxyError::SelfDestined { .. })
    ));
    assert!(validate_original_dst("0.0.0.0:443".parse().unwrap(), local).is_err());
    assert!(validate_original_dst("203.0.113.5:0".parse().unwrap(), local).is_err());
    assert_eq!(
        validate_original_dst("203.0.113.5:443".parse().unwrap(), local).unwrap(),
        "203.0.113.5:443".parse::<SocketAddr>().unwrap()
    );
}

// ---------- 4. Incremental reload preserving DNS cache + pooled relay idle footprint ----------

#[tokio::test]
async fn incremental_reload_preserves_exit_dns_cache_and_established_conns() {
    let echo = spawn_echo_server().await;
    let hits_a = Arc::new(AtomicUsize::new(0));
    let hits_b = Arc::new(AtomicUsize::new(0));
    let dns_hits = Arc::new(AtomicUsize::new(0));
    let dns_srv = spawn_mock_dns_tcp(
        Ipv4Addr::new(203, 0, 113, 77),
        300,
        Duration::ZERO,
        Arc::clone(&dns_hits),
    )
    .await;
    let proxy_a = spawn_mock_socks5(None, Arc::clone(&hits_a), None, None).await;
    let proxy_b = spawn_mock_socks5(None, Arc::clone(&hits_b), None, None).await;

    let engine = ProxyEngine::new(Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        dns_upstream: dns_srv.to_string(),
        allow_loopback_targets: true,
        routes: vec![Route {
            vm_ip: "10.0.0.1".to_owned(),
            proxy_url: format!("socks5h://{proxy_a}"),
            proxy_id: Some("exit-a".to_owned()),
            ..Default::default()
        }],
        ..Default::default()
    })
    .unwrap();

    // Populate DNS cache on exit-a.
    let q = build_dns_query(0x4242, &[("api.example.com.", DNS_TYPE_A)], false, false);
    let _ = engine
        .resolve_dns(&q, Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))))
        .await
        .unwrap();
    assert_eq!(dns_hits.load(Ordering::Relaxed), 1);

    // Keep an active TCP connection through exit-a across reload.
    let (mut old_c, old_s) = tcp_pair().await;
    let eng_c = Arc::clone(&engine);
    let old_task = tokio::spawn(async move {
        forward_tcp_direct(
            &eng_c,
            old_s,
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            &echo.to_string(),
        )
        .await
    });
    old_c.write_all(b"via-a").await.unwrap();
    let mut b = [0u8; 5];
    old_c.read_exact(&mut b).await.unwrap();
    assert_eq!(&b, b"via-a");

    // Idle connection holds ZERO checked-out buffers from BufferPool!
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(engine.buffer_pool.stats().in_use, 0);

    // Reload: keep exit-a, add route for 10.0.0.2 -> exit-b.
    let receipt = engine
        .apply_full_config(Config {
            listen_tcp: "127.0.0.1:0".to_owned(),
            dns_upstream: dns_srv.to_string(),
            allow_loopback_targets: true,
            routes: vec![
                Route {
                    vm_ip: "10.0.0.1".to_owned(),
                    proxy_url: format!("socks5h://{proxy_a}"),
                    proxy_id: Some("exit-a".to_owned()),
                    ..Default::default()
                },
                Route {
                    vm_ip: "10.0.0.2".to_owned(),
                    proxy_url: format!("socks5h://{proxy_b}"),
                    proxy_id: Some("exit-b".to_owned()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(receipt.preserved_exits, 1);
    assert_eq!(receipt.exits, 2);

    // DNS cache on exit-a MUST still hit (no upstream query!).
    let q2 = build_dns_query(0x9999, &[("api.example.com.", DNS_TYPE_A)], false, false);
    let r2 = engine
        .resolve_dns(&q2, Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))))
        .await
        .unwrap();
    assert_eq!(u16::from_be_bytes([r2[0], r2[1]]), 0x9999);
    assert_eq!(
        dns_hits.load(Ordering::Relaxed),
        1,
        "preserved exit must keep DNS cache across reload"
    );

    // Established connection still works after reload.
    old_c.write_all(b"still").await.unwrap();
    old_c.read_exact(&mut b).await.unwrap();
    assert_eq!(&b, b"still");
    drop(old_c);
    let _ = old_task.await.unwrap();

    // Bad config reload & listen change rejected without mutating live ArcSwap.
    let before_rev = engine.snapshot().route_rev;
    assert!(
        engine
            .apply_full_config(Config {
                listen_tcp: "127.0.0.1:9".to_owned(),
                proxy_url: format!("socks5h://{proxy_a}"),
                ..Default::default()
            })
            .is_err()
    );
    assert!(
        engine
            .apply_full_config(Config {
                listen_tcp: "127.0.0.1:0".to_owned(),
                proxy_url: "ftp://bad:21".to_owned(),
                ..Default::default()
            })
            .is_err()
    );
    assert_eq!(engine.snapshot().route_rev, before_rev);
}

#[tokio::test]
async fn relay_idle_close_vs_no_total_duration_and_buffer_pool_reuse() {
    let pool = BufferPool::new(4096, 8);
    {
        let _b1 = pool.checkout();
        assert_eq!(pool.stats().in_use, 1);
    }
    assert_eq!(pool.stats().in_use, 0);
    assert_eq!(pool.stats().pooled, 1);
    {
        let _b2 = pool.checkout();
        assert_eq!(pool.stats().reuses, 1);
    }

    let echo = spawn_echo_server().await;
    let socks = spawn_mock_socks5(None, Arc::new(AtomicUsize::new(0)), None, Some(echo)).await;
    let engine = ProxyEngine::new(Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        proxy_url: format!("socks5h://{socks}"),
        idle_close_ms: 120,
        ..Default::default()
    })
    .unwrap();

    // Active connection sending bytes every 50ms lives PAST 120ms (no total stream deadline!).
    let (mut c, s) = tcp_pair().await;
    let eng_c = Arc::clone(&engine);
    let t = tokio::spawn(async move {
        forward_tcp_direct(
            &eng_c,
            s,
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            "203.0.113.1:80",
        )
        .await
    });
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        c.write_all(b"x").await.unwrap();
        let mut r = [0u8; 1];
        c.read_exact(&mut r).await.unwrap();
        assert_eq!(&r, b"x");
    }
    // Now stay silent past 120ms -> closed with `idle_close`.
    let err = t.await.unwrap().unwrap_err();
    assert_eq!(err.class(), "idle_close");
}

// ---------- 5. DNS cold-miss singleflight, empty types, LRU, per-exit domain_forward ----------

#[tokio::test]
async fn dns_cold_miss_singleflight_and_empty_types_override() {
    let dns_hits = Arc::new(AtomicUsize::new(0));
    let dns_srv = spawn_mock_dns_tcp(
        Ipv4Addr::new(198, 51, 100, 44),
        120,
        Duration::from_millis(120),
        Arc::clone(&dns_hits),
    )
    .await;
    let socks = spawn_mock_socks5(None, Arc::new(AtomicUsize::new(0)), None, None).await;

    let engine = ProxyEngine::new(Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        proxy_url: format!("socks5h://{socks}"),
        dns_upstream: dns_srv.to_string(),
        dns_empty_types: vec![64, 65],
        allow_loopback_targets: true,
        ..Default::default()
    })
    .unwrap();

    // dns_empty_types: SVCB(64) / HTTPS(65) return NOERROR empty reply without hitting upstream.
    let q_https = build_dns_query(0x1234, &[("example.com.", 65)], true, true);
    let r_https = engine.resolve_dns(&q_https, None).await.unwrap();
    let p_https = parse_dns_message(&r_https).unwrap();
    assert_eq!(p_https.header.id, 0x1234);
    assert!(p_https.header.qr && p_https.header.ra && p_https.header.rd && p_https.header.cd);
    assert!(!p_https.header.ad);
    assert_eq!(p_https.header.rcode, DNS_RCODE_NOERROR);
    assert!(p_https.answers.is_empty() && p_https.additionals.is_empty());

    // Mixed question [A(1), HTTPS(65)] -> FORMERR, still zero upstream hit!
    let q_mix = build_dns_query(
        0x1235,
        &[("example.com.", DNS_TYPE_A), ("example.com.", 65)],
        false,
        false,
    );
    let r_mix = engine.resolve_dns(&q_mix, None).await.unwrap();
    assert_eq!(
        parse_dns_message(&r_mix).unwrap().header.rcode,
        DNS_RCODE_FORMERR
    );
    assert_eq!(dns_hits.load(Ordering::Relaxed), 0);

    // Cold-miss singleflight: 10 concurrent identical cold queries -> EXACTLY 1 upstream call!
    let mut handles = Vec::new();
    for i in 0..10u16 {
        let eng = Arc::clone(&engine);
        handles.push(tokio::spawn(async move {
            let qid = 0x5000 + i;
            let q = build_dns_query(qid, &[("cold.example.com.", DNS_TYPE_A)], false, false);
            let r = eng.resolve_dns(&q, None).await.unwrap();
            (qid, r)
        }));
    }
    for h in handles {
        let (qid, r) = h.await.unwrap();
        let parsed = parse_dns_message(&r).unwrap();
        assert_eq!(parsed.header.id, qid, "each follower gets its own query ID");
        assert_eq!(parsed.answers.len(), 1);
    }
    assert_eq!(
        dns_hits.load(Ordering::Relaxed),
        1,
        "singleflight must coalesce to 1 upstream call"
    );
    assert_eq!(
        engine
            .metrics
            .dns_singleflight_coalesced
            .load(Ordering::Relaxed),
        9
    );
}

#[test]
fn dns_lru_evicts_oldest_without_clearing_and_clamps_ttl() {
    let global = Arc::new(AtomicUsize::new(0));
    let cache = DnsCache::new(2, Arc::clone(&global), 3);

    let insert = |name: &str, id: u16, ttl: u32, now: u64| {
        let q = build_dns_query(id, &[(name, DNS_TYPE_A)], false, false);
        let (_, key) = proxy_core::dns::extract_query_key(&q).unwrap();
        let r = build_dns_a_reply(id, name, Ipv4Addr::new(1, 2, 3, 4), ttl);
        cache.store(key, id, &r, now);
    };
    let get = |name: &str, id: u16, now: u64| {
        let q = build_dns_query(id, &[(name, DNS_TYPE_A)], false, false);
        let (parsed, key) = proxy_core::dns::extract_query_key(&q).unwrap();
        cache.lookup(&key, &q, &parsed, now)
    };

    insert("a.example.", 1, 9999, 1_000);
    insert("b.example.", 2, 120, 1_000);
    // Touch a.example so b.example is LRU.
    let (ra, stale) = get("a.example.", 10, 1_000).unwrap();
    assert!(!stale);
    // TTL clamped to maxFresh (10m = 600s).
    let pa = parse_dns_message(&ra).unwrap();
    assert_eq!(pa.answers[0].ttl, 600);

    // Inserting c.example must evict ONLY b.example (NOT clear() the whole cache!).
    insert("c.example.", 3, 120, 1_000);
    assert_eq!(cache.len(), 2);
    assert!(
        get("a.example.", 11, 1_000).is_some(),
        "hot entry must survive LRU eviction"
    );
    assert!(
        get("b.example.", 12, 1_000).is_none(),
        "LRU entry must be evicted"
    );
    assert!(get("c.example.", 13, 1_000).is_some());

    // Stale-while-revalidate past 600s returns stale=true with TTL=30.
    let (rs, is_stale) = get("a.example.", 14, 1_000 + 601_000).unwrap();
    assert!(is_stale);
    assert_eq!(parse_dns_message(&rs).unwrap().answers[0].ttl, 30);

    // Negative SOA entry clamped to 60s and never served stale.
    let qn = build_dns_query(20, &[("nope.example.", DNS_TYPE_A)], false, false);
    let (pn, kn) = proxy_core::dns::extract_query_key(&qn).unwrap();
    let rn = build_dns_nxdomain_soa(20, "nope.example.", 300, 180);
    cache.store(kn.clone(), 20, &rn, 1_000);
    assert!(cache.lookup(&kn, &qn, &pn, 1_000 + 59_000).is_some());
    assert!(
        cache.lookup(&kn, &qn, &pn, 1_000 + 61_000).is_none(),
        "negative answers must never be served stale"
    );
}

fn build_test_tls_client_hello(sni: Option<&str>) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&[0x03, 0x03]); // TLS 1.2 legacy version
    body.extend_from_slice(&[0u8; 32]); // random
    body.push(0x00); // session_id_len = 0
    body.extend_from_slice(&[0x00, 0x02, 0x13, 0x01]); // cipher_suites
    body.extend_from_slice(&[0x01, 0x00]); // compression_methods
    if let Some(host) = sni {
        let host_bytes = host.as_bytes();
        let entry_len = 3 + host_bytes.len();
        let ext_data_len = 2 + entry_len;
        let ext_total = 4 + ext_data_len;
        body.extend_from_slice(&(ext_total as u16).to_be_bytes());
        body.extend_from_slice(&0x0000u16.to_be_bytes()); // server_name extension
        body.extend_from_slice(&(ext_data_len as u16).to_be_bytes());
        body.extend_from_slice(&(entry_len as u16).to_be_bytes());
        body.push(0x00); // host_name
        body.extend_from_slice(&(host_bytes.len() as u16).to_be_bytes());
        body.extend_from_slice(host_bytes);
    }
    let hs_len = body.len();
    let mut hs = Vec::with_capacity(4 + hs_len);
    hs.push(0x01); // ClientHello
    hs.push(((hs_len >> 16) & 0xff) as u8);
    hs.push(((hs_len >> 8) & 0xff) as u8);
    hs.push((hs_len & 0xff) as u8);
    hs.extend_from_slice(&body);

    let mut rec = Vec::with_capacity(5 + hs.len());
    rec.extend_from_slice(&[0x16, 0x03, 0x01]);
    rec.extend_from_slice(&(hs.len() as u16).to_be_bytes());
    rec.extend_from_slice(&hs);
    rec
}

#[tokio::test]
async fn per_exit_domain_forward_isolated_and_ambiguous_ip_recovers_sni_or_falls_back_literal() {
    let echo = spawn_echo_server().await;
    let hits_a = Arc::new(AtomicUsize::new(0));
    let seen_a = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let seen_b = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let socks_a = spawn_mock_socks5(
        None,
        Arc::clone(&hits_a),
        Some(Arc::clone(&seen_a)),
        Some(echo),
    )
    .await;
    let socks_b = spawn_mock_socks5(
        None,
        Arc::new(AtomicUsize::new(0)),
        Some(Arc::clone(&seen_b)),
        Some(echo),
    )
    .await;

    // domain_forward + shared routes is now allowed because DomainTable is per-exit!
    let engine = ProxyEngine::new(Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        domain_forward: true,
        routes: vec![
            Route {
                vm_ip: "10.0.0.1".to_owned(),
                proxy_url: format!("socks5h://{socks_a}"),
                proxy_id: Some("exit-a".to_owned()),
                ..Default::default()
            },
            Route {
                vm_ip: "10.0.0.2".to_owned(),
                proxy_url: format!("socks5h://{socks_b}"),
                proxy_id: Some("exit-b".to_owned()),
                ..Default::default()
            },
        ],
        ..Default::default()
    })
    .unwrap();

    let shared_cdn_ip = Ipv4Addr::new(203, 0, 113, 50);
    let now = engine.clock.now_ms();
    let exit_a = engine.snapshot().exits.get("exit-a").unwrap().clone();
    let exit_b = engine.snapshot().exits.get("exit-b").unwrap().clone();

    // Exit A observes CNAME -> shared_cdn_ip for alpha.example.com.
    exit_a.domain_table.observe(
        &build_dns_cname_a_reply(1, "alpha.example.com.", "edge.cdn.net.", shared_cdn_ip, 300),
        now,
    );
    // Exit B observes DIFFERENT name beta.example.com -> same shared_cdn_ip!
    exit_b.domain_table.observe(
        &build_dns_a_reply(2, "beta.example.com.", shared_cdn_ip, 300),
        now,
    );

    // 1. Unique IP fast-path: both forward cleanly with their own exit's hostname (no cross-exit pollution).
    let (mut ca, sa) = tcp_pair().await;
    let eng1 = Arc::clone(&engine);
    let ta = tokio::spawn(async move {
        forward_tcp_direct(
            &eng1,
            sa,
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            "203.0.113.50:80",
        )
        .await
    });
    ca.write_all(b"a").await.unwrap();
    drop(ca);
    let _ = ta.await.unwrap();
    assert_eq!(seen_a.lock().as_slice(), &["alpha.example.com:80"]);

    let (mut cb, sb) = tcp_pair().await;
    let eng2 = Arc::clone(&engine);
    let tb = tokio::spawn(async move {
        forward_tcp_direct(
            &eng2,
            sb,
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)),
            "203.0.113.50:80",
        )
        .await
    });
    cb.write_all(b"b").await.unwrap();
    drop(cb);
    let _ = tb.await.unwrap();
    assert_eq!(seen_b.lock().as_slice(), &["beta.example.com:80"]);

    // 2. Add a SECOND hostname for the same IP inside Exit A -> ambiguous shared IP!
    exit_a.domain_table.observe(
        &build_dns_a_reply(3, "gamma.example.com.", shared_cdn_ip, 300),
        now,
    );
    // Direct DomainTable::rewrite still refuses to guess without client bytes.
    assert_eq!(
        exit_a
            .domain_table
            .rewrite("203.0.113.50:443", now)
            .unwrap_err()
            .class(),
        "ambiguous_domain"
    );

    // 2a. TLS ClientHello with observed SNI `gamma.example.com` on port 443:
    //     recovers exact hostname AND replays the full ClientHello bytes without RST.
    seen_a.lock().clear();
    let hello = build_test_tls_client_hello(Some("gamma.example.com"));
    let (mut c_tls, s_tls) = tcp_pair().await;
    let eng_tls = Arc::clone(&engine);
    let t_tls = tokio::spawn(async move {
        forward_tcp_direct(
            &eng_tls,
            s_tls,
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            "203.0.113.50:443",
        )
        .await
    });
    c_tls.write_all(&hello).await.unwrap();
    let mut echoed = vec![0u8; hello.len()];
    c_tls.read_exact(&mut echoed).await.unwrap();
    assert_eq!(
        echoed, hello,
        "peeked ClientHello must be replayed intact to upstream"
    );
    drop(c_tls);
    t_tls.await.unwrap().unwrap();
    assert_eq!(seen_a.lock().as_slice(), &["gamma.example.com:443"]);

    // 2b. Plaintext HTTP/1.1 Host header on port 80 recovers `alpha.example.com`.
    seen_a.lock().clear();
    let http_req = b"GET /ok HTTP/1.1\r\nHost: alpha.example.com:80\r\n\r\n";
    let (mut c_http, s_http) = tcp_pair().await;
    let eng_http = Arc::clone(&engine);
    let t_http = tokio::spawn(async move {
        forward_tcp_direct(
            &eng_http,
            s_http,
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            "203.0.113.50:80",
        )
        .await
    });
    c_http.write_all(http_req).await.unwrap();
    let mut http_echo = vec![0u8; http_req.len()];
    c_http.read_exact(&mut http_echo).await.unwrap();
    assert_eq!(http_echo.as_slice(), http_req.as_slice());
    drop(c_http);
    t_http.await.unwrap().unwrap();
    assert_eq!(seen_a.lock().as_slice(), &["alpha.example.com:80"]);

    // 2c. TLS ClientHello WITHOUT SNI falls back cleanly to literal IP (no RST).
    seen_a.lock().clear();
    let no_sni_hello = build_test_tls_client_hello(None);
    let (mut c_nosni, s_nosni) = tcp_pair().await;
    let eng_nosni = Arc::clone(&engine);
    let t_nosni = tokio::spawn(async move {
        forward_tcp_direct(
            &eng_nosni,
            s_nosni,
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            "203.0.113.50:443",
        )
        .await
    });
    c_nosni.write_all(&no_sni_hello).await.unwrap();
    let mut nosni_echo = vec![0u8; no_sni_hello.len()];
    c_nosni.read_exact(&mut nosni_echo).await.unwrap();
    assert_eq!(nosni_echo, no_sni_hello);
    drop(c_nosni);
    t_nosni.await.unwrap().unwrap();
    assert_eq!(seen_a.lock().as_slice(), &["203.0.113.50:443"]);

    // 2d. Non-TLS/non-HTTP payload falls back cleanly to literal IP (no RST).
    seen_a.lock().clear();
    let raw_payload = b"raw-tcp-banner";
    let (mut c_raw, s_raw) = tcp_pair().await;
    let eng_raw = Arc::clone(&engine);
    let t_raw = tokio::spawn(async move {
        forward_tcp_direct(
            &eng_raw,
            s_raw,
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            "203.0.113.50:443",
        )
        .await
    });
    c_raw.write_all(raw_payload).await.unwrap();
    let mut raw_echo = vec![0u8; raw_payload.len()];
    c_raw.read_exact(&mut raw_echo).await.unwrap();
    assert_eq!(raw_echo.as_slice(), raw_payload.as_slice());
    drop(c_raw);
    t_raw.await.unwrap().unwrap();
    assert_eq!(seen_a.lock().as_slice(), &["203.0.113.50:443"]);

    // 2e. Spoofed / unobserved / loopback SNI MUST NOT be forwarded as hostname; falls back to literal IP.
    for bad_sni in ["localhost", "evil.internal"] {
        seen_a.lock().clear();
        let spoof_hello = build_test_tls_client_hello(Some(bad_sni));
        let (mut c_bad, s_bad) = tcp_pair().await;
        let eng_bad = Arc::clone(&engine);
        let t_bad = tokio::spawn(async move {
            forward_tcp_direct(
                &eng_bad,
                s_bad,
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
                "203.0.113.50:443",
            )
            .await
        });
        c_bad.write_all(&spoof_hello).await.unwrap();
        let mut bad_echo = vec![0u8; spoof_hello.len()];
        c_bad.read_exact(&mut bad_echo).await.unwrap();
        assert_eq!(bad_echo, spoof_hello);
        drop(c_bad);
        t_bad.await.unwrap().unwrap();
        assert_eq!(
            seen_a.lock().as_slice(),
            &["203.0.113.50:443"],
            "spoofed SNI {bad_sni} must not override destination"
        );
    }

    // 2f. CRAG OAuth KIN-BLOCK\n banner on TCP/443 is STILL blocked fail-closed without dialing!
    let hits_before_block = hits_a.load(Ordering::Relaxed);
    let (mut c_blk, s_blk) = tcp_pair().await;
    c_blk.write_all(OAUTH_BLOCK_BANNER).await.unwrap();
    let blk_err = forward_tcp_direct(
        &engine,
        s_blk,
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
        "203.0.113.50:443",
    )
    .await
    .unwrap_err();
    assert_eq!(blk_err.class(), "oauth_token_blocked");
    assert_eq!(hits_a.load(Ordering::Relaxed), hits_before_block);

    let snap = engine.metrics.snapshot();
    assert_eq!(snap.tcp_ambiguous_domain_rejected, 0);
    assert_eq!(snap.tcp_ambiguous_domain_sni_recovered, 2);
    assert_eq!(snap.tcp_ambiguous_domain_literal_fallback, 4);

    // Bounded LRU check on DomainTable directly.
    let dt = DomainTable::new(2);
    dt.observe(
        &build_dns_a_reply(1, "d1.test.", Ipv4Addr::new(198, 51, 100, 1), 60),
        1000,
    );
    dt.observe(
        &build_dns_a_reply(2, "d2.test.", Ipv4Addr::new(198, 51, 100, 2), 60),
        1000,
    );
    dt.observe(
        &build_dns_a_reply(3, "d3.test.", Ipv4Addr::new(198, 51, 100, 3), 60),
        1000,
    );
    assert_eq!(dt.len(), 2);
}

#[tokio::test]
async fn dns_udp_and_pipelined_tcp_listeners_fallback_and_servfail() {
    let hits_good = Arc::new(AtomicUsize::new(0));
    let good_dns = spawn_mock_dns_tcp(
        Ipv4Addr::new(203, 0, 113, 9),
        60,
        Duration::ZERO,
        Arc::clone(&hits_good),
    )
    .await;
    // Closed port as primary DNS upstream -> forces fallback to good_dns and sticks!
    let (_held, dead_dns) = refusing_port();

    let socks = spawn_mock_socks5(None, Arc::new(AtomicUsize::new(0)), None, None).await;
    let engine = ProxyEngine::new(Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        listen_dns: "127.0.0.1:0".to_owned(),
        proxy_url: format!("socks5h://{socks}"),
        dns_upstream: format!("{dead_dns},{good_dns}"),
        dns_cache_disabled: true,
        allow_loopback_targets: true,
        ..Default::default()
    })
    .unwrap();
    let dp = start_data_plane(Arc::clone(&engine)).await.unwrap();
    let udp_addr = dp.addrs.dns_udp.unwrap();
    let tcp_addr = dp.addrs.dns_tcp.unwrap();

    // UDP query falls back to good_dns and flips preferred upstream index to 1.
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let q1 = build_dns_query(0x7001, &[("one.example.", DNS_TYPE_A)], false, false);
    sock.send_to(&q1, udp_addr).await.unwrap();
    let mut rbuf = [0u8; 512];
    let (n, _) = tokio::time::timeout(Duration::from_secs(3), sock.recv_from(&mut rbuf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        parse_dns_message(&rbuf[..n]).unwrap().header.rcode,
        DNS_RCODE_NOERROR
    );
    let def_exit = engine.snapshot().default_exit.clone().unwrap();
    assert_eq!(def_exit.preferred_upstream.load(Ordering::Relaxed), 1);

    // TCP DNS: two sequential queries on the SAME TCP connection.
    let mut tc = TcpStream::connect(tcp_addr).await.unwrap();
    for qid in [0x7002u16, 0x7003u16] {
        let q = build_dns_query(qid, &[("two.example.", DNS_TYPE_A)], false, false);
        let mut f = Vec::with_capacity(2 + q.len());
        f.extend_from_slice(&(q.len() as u16).to_be_bytes());
        f.extend_from_slice(&q);
        tc.write_all(&f).await.unwrap();
        let mut h = [0u8; 2];
        tc.read_exact(&mut h).await.unwrap();
        let mut body = vec![0u8; usize::from(u16::from_be_bytes(h))];
        tc.read_exact(&mut body).await.unwrap();
        assert_eq!(parse_dns_message(&body).unwrap().header.id, qid);
    }
    drop(tc);

    // All upstreams down -> UDP returns SERVFAIL cleanly.
    engine
        .apply_full_config(Config {
            listen_tcp: "127.0.0.1:0".to_owned(),
            listen_dns: "127.0.0.1:0".to_owned(),
            proxy_url: format!("socks5h://{socks}"),
            dns_upstream: dead_dns.to_string(),
            dns_attempt_timeout_ms: 400,
            allow_loopback_targets: true,
            ..Default::default()
        })
        .unwrap();
    let q_fail = build_dns_query(0x7004, &[("fail.example.", DNS_TYPE_A)], false, false);
    sock.send_to(&q_fail, udp_addr).await.unwrap();
    let (nf, _) = tokio::time::timeout(Duration::from_secs(3), sock.recv_from(&mut rbuf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        parse_dns_message(&rbuf[..nf]).unwrap().header.rcode,
        DNS_RCODE_SERVFAIL
    );

    assert_eq!(dp.shutdown_and_drain(Duration::from_secs(2)).await, 0);
}

// ---------- 6. 6-state FSM, MANUALLY_DISABLED, boot_grace, FleetCircuitBreaker, prober ----------

#[test]
fn fsm_six_states_boot_grace_and_manually_disabled_never_resurrects() {
    let cfg = FsmConfig {
        boot_grace_ms: 60_000,
        degraded_threshold: 1,
        cooldown_threshold: 2,
        quarantine_threshold: 4,
        cooldown_base_ms: 10_000,
        cooldown_max_ms: 60_000,
        // Sticky quarantine for this walk-through; the timed recheck has its own test below.
        quarantine_recheck_ms: 0,
        fleet_window_ms: 60_000,
        fleet_threshold_pct: 25,
        fleet_min_active: 4,
    };
    let fsm = ExitFsm::new(1_000, cfg.clone(), false, false);
    assert_eq!(fsm.snapshot().health, ExitHealthState::Unknown);

    // During boot_grace, Timeout does NOT escalate state.
    fsm.record_failure(10_000, FailureKind::Timeout, "dial timed out", false);
    fsm.record_failure(20_000, FailureKind::Timeout, "dial timed out", false);
    assert_eq!(fsm.snapshot().health, ExitHealthState::Unknown);
    assert!(fsm.check_admissible(20_000).is_ok());

    // Transport error is NOT exempt during boot_grace!
    fsm.record_failure(25_000, FailureKind::Transport, "conn refused", false);
    assert_eq!(fsm.snapshot().health, ExitHealthState::Degraded);

    // Success -> HEALTHY.
    fsm.record_success(30_000, false);
    assert_eq!(fsm.snapshot().health, ExitHealthState::Healthy);

    // Past boot_grace, Timeout escalates: DEGRADED -> COOLDOWN -> HALF_OPEN -> COOLDOWN -> QUARANTINED.
    fsm.record_failure(70_000, FailureKind::Timeout, "t1", false);
    assert_eq!(fsm.snapshot().health, ExitHealthState::Degraded);
    fsm.record_failure(71_000, FailureKind::Timeout, "t2", false);
    assert!(matches!(
        fsm.snapshot().health,
        ExitHealthState::Cooldown { .. }
    ));
    assert_eq!(fsm.check_admissible(75_000), Err("cooldown"));
    // Cooldown expires -> HALF_OPEN.
    assert!(fsm.check_admissible(82_000).is_ok());
    assert_eq!(fsm.snapshot().health, ExitHealthState::HalfOpen);
    // Failure in HALF_OPEN -> back to COOLDOWN, then QUARANTINED at threshold 4.
    fsm.record_failure(82_500, FailureKind::Timeout, "t3", false);
    assert!(matches!(
        fsm.snapshot().health,
        ExitHealthState::Cooldown { .. }
    ));
    fsm.record_failure(120_000, FailureKind::Timeout, "t4", false);
    assert!(matches!(
        fsm.snapshot().health,
        ExitHealthState::Quarantined {
            reason: FailureKind::Timeout
        }
    ));
    assert_eq!(fsm.check_admissible(999_999), Err("quarantined"));

    // Immediate quarantine on AuthFailed (407) & TlsVerifyFailed (MITM) even during boot_grace.
    let f407 = ExitFsm::new(0, cfg.clone(), false, false);
    f407.record_failure(1_000, FailureKind::AuthFailed, "407", false);
    assert_eq!(
        f407.snapshot().health,
        ExitHealthState::Quarantined {
            reason: FailureKind::AuthFailed
        }
    );
    let ftls = ExitFsm::new(0, cfg, false, false);
    ftls.record_failure(1_000, FailureKind::TlsVerifyFailed, "bad cert", false);
    assert_eq!(
        ftls.snapshot().health,
        ExitHealthState::Quarantined {
            reason: FailureKind::TlsVerifyFailed
        }
    );

    // MANUALLY_DISABLED clears last_error = None and NEVER auto-resurrects!
    ftls.manual_disable(2_000);
    let snap = ftls.snapshot();
    assert_eq!(snap.health, ExitHealthState::ManuallyDisabled);
    assert_eq!(snap.last_error, None);
    ftls.record_success(3_000, false);
    ftls.record_success(4_000, true);
    assert_eq!(
        ftls.snapshot().health,
        ExitHealthState::ManuallyDisabled,
        "MANUALLY_DISABLED must never be resurrected by success/probe"
    );
    assert_eq!(ftls.check_admissible(5_000), Err("manually_disabled"));

    // Only explicit manual_enable leaves MANUALLY_DISABLED.
    ftls.manual_enable(6_000);
    assert_eq!(ftls.snapshot().health, ExitHealthState::Unknown);

    // Orthogonal policy_blocked rejects even while HEALTHY.
    ftls.record_success(7_000, false);
    ftls.set_policy_blocked(true);
    assert_eq!(ftls.check_admissible(8_000), Err("policy_blocked"));
}

#[test]
fn fsm_network_quarantine_gets_timed_half_open_trial_auth_and_tls_stay_sticky() {
    let cfg = FsmConfig {
        boot_grace_ms: 0,
        cooldown_threshold: 1,
        quarantine_threshold: 2,
        quarantine_recheck_ms: 60_000,
        ..Default::default()
    };
    // Upstream outage: the exit trips into QUARANTINED.
    let fsm = ExitFsm::new(0, cfg.clone(), false, false);
    fsm.record_failure(1_000, FailureKind::Transport, "conn refused", false);
    fsm.record_failure(2_000, FailureKind::Transport, "conn refused", false);
    assert_eq!(
        fsm.snapshot().health,
        ExitHealthState::Quarantined {
            reason: FailureKind::Transport
        }
    );

    // Before the wait: traffic and the active prober are both turned away.
    assert_eq!(fsm.check_admissible(61_999), Err("quarantined"));
    assert_eq!(
        fsm.try_claim_active_probe(61_999, 0),
        ProbeEligibility::Skip("quarantined")
    );

    // After the wait: exactly one trial goes through as HALF_OPEN.
    assert_eq!(
        fsm.check_admissible(62_000),
        Ok(AdmissionPermit {
            acquired_half_open: true
        })
    );
    assert_eq!(fsm.snapshot().health, ExitHealthState::HalfOpen);
    assert_eq!(fsm.check_admissible(62_001), Err("half_open_busy"));

    // Upstream still down: the trial fails, the exit is quarantined again and the wait restarts.
    fsm.record_failure(62_500, FailureKind::Timeout, "still down", false);
    assert_eq!(
        fsm.snapshot().health,
        ExitHealthState::Quarantined {
            reason: FailureKind::Timeout
        }
    );
    assert_eq!(fsm.check_admissible(122_499), Err("quarantined"));

    // Upstream back: the next trial (here the active prober) passes and the exit is HEALTHY.
    assert_eq!(
        fsm.try_claim_active_probe(122_500, 0),
        ProbeEligibility::Proceed {
            acquired_half_open: true
        }
    );
    fsm.record_success(123_000, false);
    assert_eq!(fsm.snapshot().health, ExitHealthState::Healthy);
    assert_eq!(fsm.snapshot().consecutive_failures, 0);
    assert_eq!(
        fsm.check_admissible(123_001),
        Ok(AdmissionPermit {
            acquired_half_open: false
        })
    );

    // 407 and TLS-verify (suspected MITM) quarantines still need an operator.
    for kind in [FailureKind::AuthFailed, FailureKind::TlsVerifyFailed] {
        let f = ExitFsm::new(0, cfg.clone(), false, false);
        f.record_failure(1_000, kind, "operator needed", false);
        assert_eq!(f.check_admissible(10_000_000), Err("quarantined"));
        assert_eq!(
            f.try_claim_active_probe(10_000_000, 0),
            ProbeEligibility::Skip("quarantined")
        );
    }

    // quarantine_recheck_ms = 0 keeps the old sticky behaviour.
    let sticky = ExitFsm::new(
        0,
        FsmConfig {
            quarantine_recheck_ms: 0,
            ..cfg
        },
        false,
        false,
    );
    sticky.record_failure(1_000, FailureKind::Transport, "conn refused", false);
    sticky.record_failure(2_000, FailureKind::Transport, "conn refused", false);
    assert_eq!(sticky.check_admissible(10_000_000), Err("quarantined"));
}

#[test]
fn late_network_failure_cannot_make_auth_or_tls_quarantine_retryable() {
    let cfg = FsmConfig {
        quarantine_threshold: 2,
        ..Default::default()
    };
    for reason in [FailureKind::AuthFailed, FailureKind::TlsVerifyFailed] {
        let fsm = ExitFsm::new(0, cfg.clone(), false, false);
        // Both requests passed admission before the first one quarantined the exit.
        fsm.check_admissible(1).unwrap();
        fsm.check_admissible(2).unwrap();
        fsm.record_failure(3, reason, "operator needed", false);
        fsm.record_failure(4, FailureKind::Transport, "late dial error", false);
        assert_eq!(fsm.check_admissible(600_000), Err("quarantined"));
        assert_eq!(
            fsm.snapshot().health,
            ExitHealthState::Quarantined { reason }
        );
        assert_eq!(
            fsm.try_claim_active_probe(600_000, 0),
            ProbeEligibility::Skip("quarantined")
        );
    }
}

#[test]
fn fleet_circuit_breaker_freezes_automatic_quarantine() {
    let clock = Arc::new(ManualClock::new(100_000));
    let mut cfg = Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        fsm: FsmConfig {
            boot_grace_ms: 0,
            fleet_window_ms: 60_000,
            fleet_threshold_pct: 25,
            fleet_min_active: 4,
            ..Default::default()
        },
        ..Default::default()
    };
    for i in 1..=4 {
        cfg.routes.push(Route {
            vm_ip: format!("10.20.0.{i}"),
            proxy_url: format!("socks5h://198.51.100.{i}:1080"),
            proxy_id: Some(format!("ex-{i}")),
            ..Default::default()
        });
    }
    let engine = ProxyEngine::with_options(
        cfg,
        EngineOptions {
            clock: Arc::clone(&clock) as Arc<dyn proxy_core::Clock>,
            ..Default::default()
        },
    )
    .unwrap();

    // 1 of 4 exits failing == 25% -> trips HOST_EGRESS_SUSPECT and suppresses QUARANTINED!
    let ex1 = engine.snapshot().exits.get("ex-1").unwrap().clone();
    engine.record_exit_failure(&ex1, FailureKind::AuthFailed, "407 during host flap");
    assert!(engine.health().fleet.host_egress_suspect);
    assert!(
        matches!(ex1.fsm.snapshot().health, ExitHealthState::Cooldown { .. }),
        "automatic quarantine must be frozen during HOST_EGRESS_SUSPECT, got {:?}",
        ex1.fsm.snapshot().health
    );
    assert_eq!(
        engine
            .metrics
            .quarantine_suppressed_by_fleet
            .load(Ordering::Relaxed),
        1
    );

    // Advance past 60s window -> fleet circuit breaker clears cleanly.
    clock.advance(Duration::from_secs(61));
    let status = engine.fleet.status(clock.now_ms(), 4);
    assert!(!status.host_egress_suspect);

    // Direct FleetCircuitBreaker below threshold test (1 of 5 = 20% < 25%).
    let fcb = FleetCircuitBreaker::new(&FsmConfig {
        fleet_window_ms: 60_000,
        fleet_threshold_pct: 25,
        fleet_min_active: 4,
        ..Default::default()
    });
    let (s1, _) = fcb.record_failure("a", 1_000, 5);
    assert!(!s1);
    let (s2, tr) = fcb.record_failure("b", 2_000, 5);
    assert!(s2 && tr == Some(true));
}

#[tokio::test]
async fn passive_first_and_tls_tiered_prober_respects_manually_disabled() {
    let echo = spawn_echo_server().await;
    let hits = Arc::new(AtomicUsize::new(0));
    let socks = spawn_mock_socks5(None, Arc::clone(&hits), None, Some(echo)).await;
    let clock = Arc::new(ManualClock::new(100_000));

    let engine = ProxyEngine::with_options(
        Config {
            listen_tcp: "127.0.0.1:0".to_owned(),
            allow_loopback_targets: true,
            probe: ProbeConfig {
                enabled: false,
                interval_ms: 60_000,
                timeout_ms: 1_500,
                concurrency: 4,
                jitter_pct: 0,
                default_target: echo.to_string(),
                default_tls_sni: "example.com".to_owned(),
            },
            routes: vec![
                Route {
                    vm_ip: "10.0.0.1".to_owned(),
                    proxy_url: format!("socks5h://{socks}"),
                    proxy_id: Some("l4-exit".to_owned()),
                    ..Default::default()
                },
                Route {
                    vm_ip: "10.0.0.2".to_owned(),
                    proxy_url: format!("socks5h://{socks}"),
                    proxy_id: Some("tls-lazy-exit".to_owned()),
                    tls_probe_required: true,
                    ..Default::default()
                },
                Route {
                    vm_ip: "10.0.0.3".to_owned(),
                    proxy_url: format!("socks5h://{socks}"),
                    proxy_id: Some("disabled-exit".to_owned()),
                    manually_disabled: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
        EngineOptions {
            clock: Arc::clone(&clock) as Arc<dyn proxy_core::Clock>,
            ..Default::default()
        },
    )
    .unwrap();

    // Mark l4-exit passively fresh at t=100_000 -> active probe must be skipped!
    let l4 = engine.snapshot().exits.get("l4-exit").unwrap().clone();
    engine.record_exit_success(&l4, false);
    let s1 = run_probe_pass(&engine, ProbeRequest::default()).await;
    let l4_res = s1.results.iter().find(|r| r.exit_id == "l4-exit").unwrap();
    assert!(l4_res.skipped);
    assert!(!l4_res.ok, "skipped probe item must not report ok=true");
    assert_eq!(l4_res.skip_reason.as_deref(), Some("passive_fresh"));
    assert_eq!(
        engine
            .metrics
            .probes_skipped_passive
            .load(Ordering::Relaxed),
        1
    );

    // disabled-exit is skipped and remains MANUALLY_DISABLED even with force=true!
    let dis_res = s1
        .results
        .iter()
        .find(|r| r.exit_id == "disabled-exit")
        .unwrap();
    assert!(dis_res.skipped);
    assert_eq!(dis_res.health_after, "MANUALLY_DISABLED");

    // tls-lazy-exit connects to plaintext echo server -> L4 passes, mandatory TLS handshake FAILS!
    let tls_res = s1
        .results
        .iter()
        .find(|r| r.exit_id == "tls-lazy-exit")
        .unwrap();
    assert!(tls_res.tls_checked);
    assert!(
        !tls_res.ok,
        "mandatory TLS probe must fail against non-TLS lazy forwarder"
    );

    // Advance past probe_interval -> l4-exit is actively probed and succeeds.
    clock.advance(Duration::from_secs(61));
    let s2 = run_probe_pass(
        &engine,
        ProbeRequest {
            exit_ids: vec!["l4-exit".to_owned(), "disabled-exit".to_owned()],
            force: true,
            allow_quarantine_recovery: true,
            ..Default::default()
        },
    )
    .await;
    assert!(
        s2.results
            .iter()
            .find(|r| r.exit_id == "l4-exit")
            .unwrap()
            .ok
    );
    assert_eq!(
        engine
            .snapshot()
            .exits
            .get("disabled-exit")
            .unwrap()
            .fsm
            .snapshot()
            .health,
        ExitHealthState::ManuallyDisabled
    );
}

#[tokio::test]
async fn quarantined_exit_resolves_dns_again_after_upstream_recovers_without_probes() {
    // Shared helper shape (more than one exit; a sole exit is covered by the `sole_exit_*`
    // tests): no control port, active probing off. One exit's upstream went down long
    // enough to quarantine it and is now back. Before the timed trial existed, every DNS
    // query and connection kept failing with `exit_unavailable … quarantined` until restart.
    let dns_hits = Arc::new(AtomicUsize::new(0));
    let dns_srv = spawn_mock_dns_tcp(
        Ipv4Addr::new(198, 51, 100, 45),
        120,
        Duration::ZERO,
        Arc::clone(&dns_hits),
    )
    .await;
    let socks = spawn_mock_socks5(None, Arc::new(AtomicUsize::new(0)), None, None).await;
    let clock = Arc::new(ManualClock::new(100_000));
    let engine = ProxyEngine::with_options(
        Config {
            listen_tcp: "127.0.0.1:0".to_owned(),
            routes: [("10.0.0.1", "a"), ("10.0.0.2", "b")]
                .map(|(ip, id)| Route {
                    vm_ip: ip.to_owned(),
                    proxy_url: format!("socks5h://{socks}"),
                    proxy_id: Some(id.to_owned()),
                    ..Default::default()
                })
                .to_vec(),
            dns_upstream: dns_srv.to_string(),
            allow_loopback_targets: true,
            fsm: FsmConfig {
                boot_grace_ms: 0,
                quarantine_threshold: 2,
                quarantine_recheck_ms: 60_000,
                ..Default::default()
            },
            ..Default::default()
        },
        EngineOptions {
            clock: Arc::clone(&clock) as Arc<dyn proxy_core::Clock>,
            ..Default::default()
        },
    )
    .unwrap();
    let exit = engine.snapshot().exits.get("a").unwrap().clone();
    let src = Some(IpAddr::from([10, 0, 0, 1]));
    engine.record_exit_failure(&exit, FailureKind::Transport, "upstream down");
    engine.record_exit_failure(&exit, FailureKind::Transport, "upstream down");
    assert!(matches!(
        exit.fsm.snapshot().health,
        ExitHealthState::Quarantined { .. }
    ));

    let q = build_dns_query(
        0x4242,
        &[("platform.claude.com.", DNS_TYPE_A)],
        false,
        false,
    );
    match engine.resolve_dns(&q, src).await {
        Err(ProxyError::ExitUnavailable { reason, .. }) => assert_eq!(reason, "quarantined"),
        other => panic!("expected quarantined refusal, got {other:?}"),
    }
    assert_eq!(dns_hits.load(Ordering::Relaxed), 0);

    clock.advance(Duration::from_secs(61));
    let reply = engine
        .resolve_dns(&q, src)
        .await
        .expect("trial query after quarantine_recheck_ms must go through");
    let parsed = parse_dns_message(&reply).unwrap();
    assert_eq!(parsed.header.id, 0x4242);
    assert_eq!(parsed.answers.len(), 1);
    assert_eq!(dns_hits.load(Ordering::Relaxed), 1);
    assert_eq!(exit.fsm.snapshot().health, ExitHealthState::Healthy);

    // EDNS padding bypasses the cache and cold-miss singleflight path.
    engine.record_exit_failure(&exit, FailureKind::Transport, "upstream down");
    engine.record_exit_failure(&exit, FailureKind::Transport, "upstream down");
    clock.advance(Duration::from_secs(61));
    let mut padded = build_dns_query(0x4243, &[("example.com.", DNS_TYPE_A)], false, true);
    padded.truncate(padded.len() - 2); // Replace empty OPT RDLENGTH.
    padded.extend_from_slice(&[0, 5, 0, 12, 0, 1, 0]); // One byte of padding (option 12).
    engine.resolve_dns(&padded, src).await.unwrap();
    assert_eq!(dns_hits.load(Ordering::Relaxed), 2);
    assert_eq!(exit.fsm.snapshot().health, ExitHealthState::Healthy);
}

// ---------- 7. Atomic 0600 snapshot recovery + offline_renew_only ----------

#[test]
fn snapshot_0600_restore_and_offline_renew_only() {
    let dir = std::env::temp_dir().join(format!("kin-proxy-snap-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let snap_path = dir.join("last_known_good.json");

    let cfg = Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        config_epoch: 5,
        lease_epoch: 10,
        offline_renew_only: true,
        routes: vec![Route {
            vm_ip: "10.50.0.1".to_owned(),
            proxy_url: "socks5h://198.51.100.1:1080".to_owned(),
            proxy_id: Some("p1".to_owned()),
            lease_epoch: 10,
            ..Default::default()
        }],
        ..Default::default()
    };
    let engine = ProxyEngine::with_options(
        cfg,
        EngineOptions {
            snapshot_path: Some(snap_path.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    engine.persist_current_snapshot().unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&snap_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "snapshot file must have mode 0600");
    }

    let raw = load_snapshot(&snap_path).unwrap();
    assert_eq!(raw.config_epoch, 5);
    assert_eq!(raw.lease_epoch, 10);

    // Restore from snapshot -> restored_from_snapshot == true.
    let restored = ProxyEngine::from_snapshot_file(&snap_path, EngineOptions::default()).unwrap();
    assert!(restored.snapshot().restored_from_snapshot);
    assert!(
        restored
            .snapshot()
            .route_for_ip("10.50.0.1".parse().unwrap())
            .is_ok()
    );

    // Without authoritative_sync, inserting a brand-new route is REFUSED (`OfflineRenewOnly`).
    let new_route_err = restored
        .apply_delta(RouteDeltaRequest {
            config_epoch: 5,
            lease_epoch: 10,
            authoritative_sync: false,
            upserts: vec![Route {
                vm_ip: "10.50.0.2".to_owned(),
                proxy_url: "socks5h://198.51.100.2:1080".to_owned(),
                ..Default::default()
            }],
            removes: vec![],
        })
        .unwrap_err();
    assert!(matches!(new_route_err, ProxyError::OfflineRenewOnly(_)));

    // Renewing an EXISTING route while offline succeeds.
    restored
        .apply_delta(RouteDeltaRequest {
            config_epoch: 5,
            lease_epoch: 11,
            authoritative_sync: false,
            upserts: vec![Route {
                vm_ip: "10.50.0.1".to_owned(),
                proxy_url: "socks5h://198.51.100.1:1080".to_owned(),
                proxy_id: Some("p1".to_owned()),
                lease_epoch: 11,
                ..Default::default()
            }],
            removes: vec![],
        })
        .unwrap();

    // Authoritative sync lifts offline_renew_only and permits adding/removing routes.
    let r = restored
        .apply_delta(RouteDeltaRequest {
            config_epoch: 6,
            lease_epoch: 12,
            authoritative_sync: true,
            upserts: vec![Route {
                vm_ip: "10.50.0.2".to_owned(),
                proxy_url: "socks5h://198.51.100.2:1080".to_owned(),
                lease_epoch: 12,
                ..Default::default()
            }],
            removes: vec![RouteRemoveSelector {
                vm_ip: Some("10.50.0.1".to_owned()),
                lease_epoch: 12,
                ..Default::default()
            }],
        })
        .unwrap();
    assert!(!r.restored_from_snapshot);
    assert_eq!(r.routes, 1);

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- 8. Explicit SOCKS5 + HTTP/1.1 CONNECT listeners ----------

#[tokio::test]
async fn explicit_socks5_and_http_connect_route_by_entity_key_and_fail_closed() {
    let echo = spawn_echo_server().await;
    let hits_a = Arc::new(AtomicUsize::new(0));
    let hits_b = Arc::new(AtomicUsize::new(0));
    let up_a = spawn_mock_socks5(None, Arc::clone(&hits_a), None, Some(echo)).await;
    let up_b = spawn_mock_socks5(None, Arc::clone(&hits_b), None, Some(echo)).await;

    let engine = ProxyEngine::new(Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        listen_socks: "127.0.0.1:0".to_owned(),
        listen_http: "127.0.0.1:0".to_owned(),
        explicit_auth_password: Some("shared-pw-999".to_owned()),
        routes: vec![
            Route {
                route_key: Some("acct-alpha".to_owned()),
                entity_id: Some("acct-alpha".to_owned()),
                entity_kind: Some(EntityKind::Codex),
                proxy_url: format!("socks5h://{up_a}"),
                proxy_id: Some("px-a".to_owned()),
                explicit_password: Some("alpha-only-pw".to_owned()),
                ..Default::default()
            },
            Route {
                route_key: Some("acct-beta".to_owned()),
                entity_id: Some("acct-beta".to_owned()),
                entity_kind: Some(EntityKind::ApiDirect),
                proxy_url: format!("socks5h://{up_b}"),
                proxy_id: Some("px-b".to_owned()),
                ..Default::default()
            },
            Route {
                route_key: Some("acct-blocked".to_owned()),
                entity_id: Some("acct-blocked".to_owned()),
                proxy_url: format!("socks5h://{up_a}"),
                proxy_id: Some("px-a".to_owned()),
                policy_blocked: true,
                ..Default::default()
            },
        ],
        ..Default::default()
    })
    .unwrap();

    let dp = start_data_plane(Arc::clone(&engine)).await.unwrap();
    let ex_socks = dp.addrs.explicit_socks.unwrap();
    let ex_http = dp.addrs.explicit_http.unwrap();

    // Explicit SOCKS5 routes acct-alpha -> up_a ONLY with matching per-route password.
    let ds = ProxyDialer::new(
        &format!("socks5h://acct-alpha:alpha-only-pw@{ex_socks}"),
        Duration::from_secs(2),
        None,
        false,
    )
    .unwrap();
    let mut ts = ds.dial("api.openai.com:80", None, None).await.unwrap();
    ts.write_all(b"hi-s5").await.unwrap();
    let mut r1 = [0u8; 5];
    ts.read_exact(&mut r1).await.unwrap();
    assert_eq!(&r1, b"hi-s5");
    drop(ts);
    assert_eq!(hits_a.load(Ordering::Relaxed), 1);

    // Wrong password (even shared password when per-route password is set) rejected fail-closed.
    let ds_wrong = ProxyDialer::new(
        &format!("socks5h://acct-alpha:wrong-pw@{ex_socks}"),
        Duration::from_secs(2),
        None,
        false,
    )
    .unwrap();
    assert!(
        ds_wrong
            .dial("api.openai.com:80", None, None)
            .await
            .unwrap_err()
            .is_auth_failure()
    );

    // Bare `proxy_id` ("px-a") MUST NOT bypass `by_key` / `policy_blocked` / `entity_sem`!
    let ds_bypass = ProxyDialer::new(
        &format!("socks5h://px-a:shared-pw-999@{ex_socks}"),
        Duration::from_secs(2),
        None,
        false,
    )
    .unwrap();
    assert!(
        ds_bypass
            .dial("api.openai.com:80", None, None)
            .await
            .is_err()
    );
    assert!(engine.snapshot().route_for_key(Some("px-a")).is_err());

    // Explicit SOCKS5 without auth in multi-route mode fails closed.
    let ds_anon = ProxyDialer::new(
        &format!("socks5h://{ex_socks}"),
        Duration::from_secs(2),
        None,
        false,
    )
    .unwrap();
    assert!(ds_anon.dial("api.openai.com:80", None, None).await.is_err());

    // Explicit HTTP CONNECT routes acct-beta -> up_b using shared password.
    let dh = ProxyDialer::new(
        &format!("http://acct-beta:shared-pw-999@{ex_http}"),
        Duration::from_secs(2),
        None,
        false,
    )
    .unwrap();
    let mut th = dh.dial("api.openai.com:80", None, None).await.unwrap();
    th.write_all(b"hi-hc").await.unwrap();
    let mut r2 = [0u8; 5];
    th.read_exact(&mut r2).await.unwrap();
    assert_eq!(&r2, b"hi-hc");
    drop(th);
    assert_eq!(hits_b.load(Ordering::Relaxed), 1);

    // Wrong password on explicit HTTP CONNECT returns 407 (AuthFailed).
    let dh_wrong = ProxyDialer::new(
        &format!("http://acct-beta:WRONG@{ex_http}"),
        Duration::from_secs(2),
        None,
        false,
    )
    .unwrap();
    assert!(
        dh_wrong
            .dial("api.openai.com:80", None, None)
            .await
            .unwrap_err()
            .is_auth_failure()
    );

    // Explicit HTTP CONNECT without auth returns 407 (AuthFailed).
    let dh_anon = ProxyDialer::new(
        &format!("http://{ex_http}"),
        Duration::from_secs(2),
        None,
        false,
    )
    .unwrap();
    assert!(
        dh_anon
            .dial("api.openai.com:80", None, None)
            .await
            .unwrap_err()
            .is_auth_failure()
    );

    // Explicit HTTP CONNECT with unknown route_key returns 403.
    let dh_unk = ProxyDialer::new(
        &format!("http://no-such:shared-pw-999@{ex_http}"),
        Duration::from_secs(2),
        None,
        false,
    )
    .unwrap();
    assert!(dh_unk.dial("api.openai.com:80", None, None).await.is_err());

    // Policy-blocked route rejected even with valid password.
    let dh_blk = ProxyDialer::new(
        &format!("http://acct-blocked:shared-pw-999@{ex_http}"),
        Duration::from_secs(2),
        None,
        false,
    )
    .unwrap();
    assert!(dh_blk.dial("api.openai.com:80", None, None).await.is_err());

    // Multi-route engine with NO explicit password configured MUST fail closed.
    let eng_nopw = ProxyEngine::new(Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        routes: vec![Route {
            route_key: Some("acct-x".to_owned()),
            proxy_url: format!("socks5h://{up_a}"),
            ..Default::default()
        }],
        ..Default::default()
    })
    .unwrap();
    assert!(matches!(
        eng_nopw
            .snapshot()
            .authenticate_explicit_route(Some("acct-x"), Some("anything")),
        Err(ref e) if e.is_auth_failure()
    ));

    assert_eq!(dp.shutdown_and_drain(Duration::from_secs(2)).await, 0);
}

// Disposable loopback-only test CA (CA:TRUE) + leaf certificate (CA:FALSE, SAN=localhost,127.0.0.1).
const TEST_CA_DER: &[u8] = &[
    0x30, 0x82, 0x01, 0x9d, 0x30, 0x82, 0x01, 0x43, 0xa0, 0x03, 0x02, 0x01, 0x02, 0x02, 0x14, 0x25,
    0x36, 0xa5, 0x5e, 0xa3, 0x85, 0x69, 0xbe, 0xa0, 0xc0, 0xa9, 0xac, 0x01, 0xc1, 0x7b, 0xb5, 0x8d,
    0x2e, 0xf3, 0x8e, 0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02, 0x30,
    0x1c, 0x31, 0x1a, 0x30, 0x18, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0c, 0x11, 0x6b, 0x69, 0x6e, 0x2d,
    0x70, 0x72, 0x6f, 0x78, 0x79, 0x2d, 0x74, 0x65, 0x73, 0x74, 0x2d, 0x63, 0x61, 0x30, 0x1e, 0x17,
    0x0d, 0x32, 0x36, 0x31, 0x32, 0x30, 0x37, 0x31, 0x37, 0x33, 0x31, 0x32, 0x35, 0x5a, 0x17, 0x0d,
    0x33, 0x36, 0x31, 0x32, 0x30, 0x34, 0x31, 0x37, 0x33, 0x31, 0x32, 0x35, 0x5a, 0x30, 0x1c, 0x31,
    0x1a, 0x30, 0x18, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0c, 0x11, 0x6b, 0x69, 0x6e, 0x2d, 0x70, 0x72,
    0x6f, 0x78, 0x79, 0x2d, 0x74, 0x65, 0x73, 0x74, 0x2d, 0x63, 0x61, 0x30, 0x59, 0x30, 0x13, 0x06,
    0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03,
    0x01, 0x07, 0x03, 0x42, 0x00, 0x04, 0x4f, 0xb1, 0xee, 0x3f, 0xa5, 0x49, 0xcf, 0xcc, 0x44, 0x63,
    0x46, 0x49, 0x36, 0x99, 0x24, 0x9b, 0x70, 0xcc, 0xe6, 0x93, 0xb7, 0x5a, 0x03, 0x55, 0x44, 0x60,
    0x08, 0x63, 0xad, 0xf0, 0x2a, 0x45, 0x0f, 0xfa, 0x56, 0x4c, 0x18, 0xa7, 0x37, 0x53, 0xf8, 0x73,
    0x06, 0x59, 0x17, 0x18, 0xf8, 0xa8, 0xe9, 0x36, 0x71, 0xc0, 0xef, 0x91, 0xe8, 0x30, 0x3d, 0xe7,
    0x8b, 0xcc, 0xce, 0x83, 0xf9, 0xfe, 0xa3, 0x63, 0x30, 0x61, 0x30, 0x1d, 0x06, 0x03, 0x55, 0x1d,
    0x0e, 0x04, 0x16, 0x04, 0x14, 0x4a, 0x87, 0xe6, 0xa9, 0x77, 0xb8, 0xf5, 0x23, 0xce, 0x1d, 0xda,
    0x47, 0xd4, 0x5f, 0x8e, 0x97, 0x44, 0x2e, 0x67, 0xb1, 0x30, 0x1f, 0x06, 0x03, 0x55, 0x1d, 0x23,
    0x04, 0x18, 0x30, 0x16, 0x80, 0x14, 0x4a, 0x87, 0xe6, 0xa9, 0x77, 0xb8, 0xf5, 0x23, 0xce, 0x1d,
    0xda, 0x47, 0xd4, 0x5f, 0x8e, 0x97, 0x44, 0x2e, 0x67, 0xb1, 0x30, 0x0f, 0x06, 0x03, 0x55, 0x1d,
    0x13, 0x01, 0x01, 0xff, 0x04, 0x05, 0x30, 0x03, 0x01, 0x01, 0xff, 0x30, 0x0e, 0x06, 0x03, 0x55,
    0x1d, 0x0f, 0x01, 0x01, 0xff, 0x04, 0x04, 0x03, 0x02, 0x01, 0x06, 0x30, 0x0a, 0x06, 0x08, 0x2a,
    0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02, 0x03, 0x48, 0x00, 0x30, 0x45, 0x02, 0x21, 0x00, 0xdf,
    0x95, 0x75, 0x96, 0xea, 0xc2, 0xd3, 0xf2, 0xdd, 0x27, 0xee, 0x28, 0x45, 0xba, 0xed, 0x21, 0x76,
    0x07, 0x81, 0xec, 0x2d, 0xfe, 0xcb, 0xb6, 0x64, 0x7c, 0x94, 0x95, 0x51, 0xe1, 0x53, 0x10, 0x02,
    0x20, 0x50, 0x44, 0x6a, 0xb5, 0x03, 0xea, 0xff, 0xd9, 0x0f, 0x6c, 0x2f, 0x85, 0x2d, 0xb9, 0x80,
    0xc6, 0x2f, 0xa4, 0xae, 0xd7, 0x68, 0x72, 0xe9, 0x1a, 0x1c, 0xaf, 0xbf, 0x8c, 0xff, 0x33, 0x9a,
    0x50,
];
const TEST_CERT_DER: &[u8] = &[
    0x30, 0x82, 0x01, 0xc4, 0x30, 0x82, 0x01, 0x6b, 0xa0, 0x03, 0x02, 0x01, 0x02, 0x02, 0x14, 0x5c,
    0xfe, 0x16, 0x86, 0x09, 0x6b, 0x0d, 0xf6, 0x8a, 0x84, 0xbf, 0x3b, 0x0c, 0x3e, 0xe7, 0x0f, 0x63,
    0x46, 0xc2, 0x53, 0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02, 0x30,
    0x1c, 0x31, 0x1a, 0x30, 0x18, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0c, 0x11, 0x6b, 0x69, 0x6e, 0x2d,
    0x70, 0x72, 0x6f, 0x78, 0x79, 0x2d, 0x74, 0x65, 0x73, 0x74, 0x2d, 0x63, 0x61, 0x30, 0x1e, 0x17,
    0x0d, 0x32, 0x36, 0x31, 0x32, 0x30, 0x37, 0x31, 0x37, 0x33, 0x31, 0x32, 0x35, 0x5a, 0x17, 0x0d,
    0x33, 0x36, 0x31, 0x32, 0x30, 0x34, 0x31, 0x37, 0x33, 0x31, 0x32, 0x35, 0x5a, 0x30, 0x14, 0x31,
    0x12, 0x30, 0x10, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0c, 0x09, 0x6c, 0x6f, 0x63, 0x61, 0x6c, 0x68,
    0x6f, 0x73, 0x74, 0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01,
    0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00, 0x04, 0xaa, 0xf5,
    0x26, 0xa0, 0x52, 0xdf, 0x70, 0xec, 0x93, 0xf3, 0x31, 0xb1, 0xb7, 0x8b, 0x50, 0xd9, 0xb2, 0x00,
    0xd1, 0x35, 0xfd, 0xb3, 0xa8, 0x33, 0x92, 0x7a, 0x6b, 0x15, 0x17, 0xea, 0x7d, 0xf9, 0x58, 0x86,
    0xc7, 0x96, 0x41, 0x55, 0x62, 0x96, 0x90, 0x99, 0xec, 0xaa, 0x90, 0xf1, 0x2b, 0xb4, 0xc4, 0x61,
    0x95, 0x0e, 0x63, 0x22, 0x1e, 0x69, 0x83, 0xa3, 0x1a, 0x84, 0x3f, 0x86, 0x6f, 0x60, 0xa3, 0x81,
    0x92, 0x30, 0x81, 0x8f, 0x30, 0x0c, 0x06, 0x03, 0x55, 0x1d, 0x13, 0x01, 0x01, 0xff, 0x04, 0x02,
    0x30, 0x00, 0x30, 0x0e, 0x06, 0x03, 0x55, 0x1d, 0x0f, 0x01, 0x01, 0xff, 0x04, 0x04, 0x03, 0x02,
    0x07, 0x80, 0x30, 0x13, 0x06, 0x03, 0x55, 0x1d, 0x25, 0x04, 0x0c, 0x30, 0x0a, 0x06, 0x08, 0x2b,
    0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01, 0x30, 0x1a, 0x06, 0x03, 0x55, 0x1d, 0x11, 0x04, 0x13,
    0x30, 0x11, 0x82, 0x09, 0x6c, 0x6f, 0x63, 0x61, 0x6c, 0x68, 0x6f, 0x73, 0x74, 0x87, 0x04, 0x7f,
    0x00, 0x00, 0x01, 0x30, 0x1d, 0x06, 0x03, 0x55, 0x1d, 0x0e, 0x04, 0x16, 0x04, 0x14, 0xa2, 0x1d,
    0x6a, 0x75, 0xb3, 0x56, 0x46, 0x43, 0x85, 0xdf, 0xc7, 0x35, 0x82, 0x78, 0xb0, 0xcf, 0xa9, 0x53,
    0x42, 0x71, 0x30, 0x1f, 0x06, 0x03, 0x55, 0x1d, 0x23, 0x04, 0x18, 0x30, 0x16, 0x80, 0x14, 0x4a,
    0x87, 0xe6, 0xa9, 0x77, 0xb8, 0xf5, 0x23, 0xce, 0x1d, 0xda, 0x47, 0xd4, 0x5f, 0x8e, 0x97, 0x44,
    0x2e, 0x67, 0xb1, 0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02, 0x03,
    0x47, 0x00, 0x30, 0x44, 0x02, 0x20, 0x50, 0x8f, 0x46, 0x9e, 0x25, 0x25, 0x79, 0x64, 0xa9, 0xc1,
    0x8a, 0x24, 0x3c, 0x69, 0x4c, 0x6c, 0xe4, 0xd1, 0xa0, 0x01, 0x30, 0x08, 0x2b, 0x9e, 0xa5, 0x38,
    0xe1, 0xd2, 0x23, 0xd3, 0x17, 0x8e, 0x02, 0x20, 0x0f, 0x74, 0xf1, 0x8f, 0xff, 0x87, 0x18, 0x74,
    0x94, 0x12, 0xb3, 0xc7, 0xf8, 0xa6, 0x98, 0x89, 0x1d, 0x23, 0x60, 0xcf, 0x49, 0x15, 0xa0, 0xdc,
    0xad, 0x76, 0xd1, 0x54, 0x2e, 0x3b, 0x49, 0x4b,
];
const TEST_KEY_DER: &[u8] = &[
    0x30, 0x81, 0x87, 0x02, 0x01, 0x00, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02,
    0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x04, 0x6d, 0x30, 0x6b, 0x02,
    0x01, 0x01, 0x04, 0x20, 0x13, 0x93, 0x3e, 0x25, 0x9d, 0x32, 0x3d, 0x36, 0x13, 0x81, 0x78, 0xbb,
    0x0b, 0x98, 0xcf, 0x3c, 0x52, 0x51, 0x89, 0x33, 0x1d, 0x8f, 0xb5, 0x7f, 0x9a, 0x47, 0xd9, 0x21,
    0x49, 0xf9, 0x91, 0x78, 0xa1, 0x44, 0x03, 0x42, 0x00, 0x04, 0xaa, 0xf5, 0x26, 0xa0, 0x52, 0xdf,
    0x70, 0xec, 0x93, 0xf3, 0x31, 0xb1, 0xb7, 0x8b, 0x50, 0xd9, 0xb2, 0x00, 0xd1, 0x35, 0xfd, 0xb3,
    0xa8, 0x33, 0x92, 0x7a, 0x6b, 0x15, 0x17, 0xea, 0x7d, 0xf9, 0x58, 0x86, 0xc7, 0x96, 0x41, 0x55,
    0x62, 0x96, 0x90, 0x99, 0xec, 0xaa, 0x90, 0xf1, 0x2b, 0xb4, 0xc4, 0x61, 0x95, 0x0e, 0x63, 0x22,
    0x1e, 0x69, 0x83, 0xa3, 0x1a, 0x84, 0x3f, 0x86, 0x6f, 0x60,
];

#[tokio::test]
async fn doh_https_via_proxy_refuses_plaintext_redirect_and_tls_mitm_never_downgrades() {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cert = rustls_pki_types::CertificateDer::from(TEST_CERT_DER.to_vec());
    let key = rustls_pki_types::PrivateKeyDer::Pkcs8(rustls_pki_types::PrivatePkcs8KeyDer::from(
        TEST_KEY_DER.to_vec(),
    ));
    let srv_cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], key)
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(srv_cfg));

    let ln = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let doh_addr = ln.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = ln.accept().await {
            let acc = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut c) = acc.accept(tcp).await else {
                    return;
                };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 2048];
                let head_end = loop {
                    let Ok(n) = c.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                if head.starts_with("POST /redirect ") {
                    let resp = "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:80/dns-query\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = c.write_all(resp.as_bytes()).await;
                    return;
                }
                let cl: usize = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim()
                            .eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())?
                    })
                    .unwrap_or(0);
                let mut body = buf[head_end..].to_vec();
                while body.len() < cl {
                    let Ok(n) = c.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    body.extend_from_slice(&tmp[..n]);
                }
                let parsed = parse_dns_message(&body[..cl]).unwrap();
                let reply = build_dns_a_reply(
                    parsed.header.id,
                    &parsed.questions[0].name_lower,
                    Ipv4Addr::new(198, 51, 100, 88),
                    120,
                );
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/dns-message\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    reply.len()
                );
                let _ = c.write_all(hdr.as_bytes()).await;
                let _ = c.write_all(&reply).await;
            });
        }
    });

    let socks_hits = Arc::new(AtomicUsize::new(0));
    let socks = spawn_mock_socks5(None, Arc::clone(&socks_hits), None, None).await;
    let q = build_dns_query(0x6101, &[("doh.example.com.", DNS_TYPE_A)], false, false);

    // 1. Plaintext `http://` initial DoH upstream MUST be refused fail-closed.
    let eng_plain = ProxyEngine::new(Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        proxy_url: format!("socks5h://{socks}"),
        dns_upstream: format!("http://{doh_addr}/dns-query"),
        allow_loopback_targets: true,
        ..Default::default()
    })
    .unwrap();
    let plain_err = eng_plain.resolve_dns(&q, None).await.unwrap_err();
    assert!(
        plain_err.to_string().contains("https:// required"),
        "expected plaintext http:// DoH refusal, got {plain_err}"
    );
    assert_eq!(socks_hits.load(Ordering::Relaxed), 0);

    // 2. Trusted `https://` DoH over proxy tunnel succeeds.
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(rustls_pki_types::CertificateDer::from(TEST_CA_DER.to_vec()))
        .unwrap();
    let engine = ProxyEngine::with_options(
        Config {
            listen_tcp: "127.0.0.1:0".to_owned(),
            proxy_url: format!("socks5h://{socks}"),
            dns_upstream: format!("https://{doh_addr}/dns-query"),
            allow_loopback_targets: true,
            ..Default::default()
        },
        EngineOptions {
            tls_roots: Some(roots.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let r = engine.resolve_dns(&q, None).await.unwrap();
    let p = parse_dns_message(&r).unwrap();
    assert_eq!(p.header.id, 0x6101);
    assert_eq!(p.answers.len(), 1);
    assert_eq!(socks_hits.load(Ordering::Relaxed), 1);

    // 3. HTTPS -> HTTP redirect downgrade MUST be refused fail-closed.
    let eng_redir = ProxyEngine::with_options(
        Config {
            listen_tcp: "127.0.0.1:0".to_owned(),
            proxy_url: format!("socks5h://{socks}"),
            dns_upstream: format!("https://{doh_addr}/redirect"),
            allow_loopback_targets: true,
            ..Default::default()
        },
        EngineOptions {
            tls_roots: Some(roots),
            ..Default::default()
        },
    )
    .unwrap();
    let redir_err = eng_redir.resolve_dns(&q, None).await.unwrap_err();
    assert!(
        redir_err.to_string().contains("non-HTTPS"),
        "expected non-HTTPS redirect refusal, got {redir_err}"
    );

    // 4. [MAJOR #4] Untrusted cert (`TlsVerifyFailed` / MITM) MUST abort immediately without
    //    falling back to plaintext DNS-over-TCP, AND quarantine exit even under `fleet_suspect`!
    let tcp_fallback_hits = Arc::new(AtomicUsize::new(0));
    let good_tcp_dns = spawn_mock_dns_tcp(
        Ipv4Addr::new(203, 0, 113, 123),
        60,
        Duration::ZERO,
        Arc::clone(&tcp_fallback_hits),
    )
    .await;
    let eng_mitm = ProxyEngine::new(Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        dns_upstream: format!("https://{doh_addr}/dns-query,{good_tcp_dns}"),
        allow_loopback_targets: true,
        fsm: FsmConfig {
            fleet_min_active: 1,
            fleet_threshold_pct: 1,
            ..Default::default()
        },
        routes: vec![Route {
            vm_ip: "10.77.0.1".to_owned(),
            proxy_url: format!("socks5h://{socks}"),
            proxy_id: Some("mitm-exit".to_owned()),
            ..Default::default()
        }],
        ..Default::default()
    })
    .unwrap();
    let mitm_err = eng_mitm
        .resolve_dns(&q, Some(IpAddr::V4(Ipv4Addr::new(10, 77, 0, 1))))
        .await
        .unwrap_err();
    assert!(
        mitm_err.is_tls_verify_failure(),
        "expected TlsVerifyFailed, got {mitm_err:?}"
    );
    assert_eq!(
        tcp_fallback_hits.load(Ordering::Relaxed),
        0,
        "TlsVerifyFailed must NEVER silently downgrade to plaintext DNS-over-TCP"
    );
    let mitm_exit = eng_mitm.snapshot().exits.get("mitm-exit").unwrap().clone();
    assert_eq!(
        mitm_exit.fsm.snapshot().health,
        ExitHealthState::Quarantined {
            reason: FailureKind::TlsVerifyFailed
        },
        "TlsVerifyFailed must quarantine immediately even during HOST_EGRESS_SUSPECT"
    );
}

#[tokio::test]
async fn socks5_ipv6_atyp_and_concurrency_backpressure_and_global_dns_cap() {
    let echo = spawn_echo_server().await;
    let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let socks = spawn_mock_socks5(
        None,
        Arc::new(AtomicUsize::new(0)),
        Some(Arc::clone(&seen)),
        Some(echo),
    )
    .await;

    // SOCKS5 ATYP 0x04 IPv6 framing.
    let dialer = ProxyDialer::new(
        &format!("socks5h://{socks}"),
        Duration::from_secs(2),
        None,
        false,
    )
    .unwrap();
    let mut t = dialer.dial("[2001:db8::1]:443", None, None).await.unwrap();
    t.write_all(b"v6").await.unwrap();
    let mut got = [0u8; 2];
    t.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"v6");
    drop(t);
    assert_eq!(seen.lock().as_slice(), &["[2001:db8::1]:443"]);

    // Per-exit concurrency backpressure (max_conns_per_exit = 1).
    let engine = ProxyEngine::new(Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        proxy_url: format!("socks5h://{socks}"),
        max_conns_per_exit: 1,
        ..Default::default()
    })
    .unwrap();
    let (mut c1, s1) = tcp_pair().await;
    let e1 = Arc::clone(&engine);
    let h1 = tokio::spawn(async move {
        forward_tcp_direct(
            &e1,
            s1,
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            "203.0.113.1:80",
        )
        .await
    });
    c1.write_all(b"hold").await.unwrap();
    let mut hb = [0u8; 4];
    c1.read_exact(&mut hb).await.unwrap();

    let (_c2, s2) = tcp_pair().await;
    let err = forward_tcp_direct(
        &engine,
        s2,
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
        "203.0.113.2:80",
    )
    .await
    .unwrap_err();
    assert_eq!(err.class(), "capacity_exceeded");
    drop(c1);
    let _ = h1.await.unwrap();

    // Node-global DNS cache cap across two separate exits.
    let global = Arc::new(AtomicUsize::new(0));
    let cache1 = DnsCache::new(10, Arc::clone(&global), 2);
    let cache2 = DnsCache::new(10, Arc::clone(&global), 2);
    for (i, name) in ["g1.test.", "g2.test."].iter().enumerate() {
        let id = (i + 1) as u16;
        let q = build_dns_query(id, &[(name, DNS_TYPE_A)], false, false);
        let (_, k) = proxy_core::dns::extract_query_key(&q).unwrap();
        let r = build_dns_a_reply(id, name, Ipv4Addr::new(1, 1, 1, 1), 60);
        cache1.store(k, id, &r, 1_000);
    }
    let q3 = build_dns_query(3, &[("g3.test.", DNS_TYPE_A)], false, false);
    let (_, k3) = proxy_core::dns::extract_query_key(&q3).unwrap();
    let r3 = build_dns_a_reply(3, "g3.test.", Ipv4Addr::new(1, 1, 1, 2), 60);
    cache2.store(k3, 3, &r3, 1_000);
    assert_eq!(global.load(Ordering::Relaxed), 2);
    assert_eq!(
        cache2.len(),
        0,
        "global cap reached by other exit skips storing"
    );
}

// ---------- 9. Red-team audit regressions (#25 Major #1–#7 & Minor) ----------

#[test]
fn active_exit_count_o1_and_transactional_reload_rollback_on_error() {
    let dir = std::env::temp_dir().join(format!("kin-proxy-tx-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // Point snapshot_path at an existing directory so rename() fails deterministically.
    let unwritable_snap = dir.join("is_a_dir");
    std::fs::create_dir_all(&unwritable_snap).unwrap();

    let engine = ProxyEngine::with_options(
        Config {
            listen_tcp: "127.0.0.1:0".to_owned(),
            dns_upstream: "1.1.1.1:53".to_owned(),
            routes: vec![
                Route {
                    vm_ip: "10.30.0.1".to_owned(),
                    proxy_url: "socks5h://198.51.100.1:1080".to_owned(),
                    proxy_id: Some("px-1".to_owned()),
                    ..Default::default()
                },
                Route {
                    vm_ip: "10.30.0.2".to_owned(),
                    proxy_url: "socks5h://198.51.100.2:1080".to_owned(),
                    proxy_id: Some("px-2".to_owned()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
        EngineOptions {
            snapshot_path: Some(unwritable_snap),
            ..Default::default()
        },
    )
    .unwrap();

    // M1: O(1) active_exit_count tracks disable/enable/policy_blocked idempotently.
    assert_eq!(engine.snapshot().active_exit_count(), 2);
    engine.disable_exit("px-1").unwrap();
    assert_eq!(engine.snapshot().active_exit_count(), 1);
    engine.disable_exit("px-1").unwrap(); // idempotent
    assert_eq!(engine.snapshot().active_exit_count(), 1);
    engine.enable_exit("px-1").unwrap();
    assert_eq!(engine.snapshot().active_exit_count(), 2);
    engine.set_exit_policy_blocked("px-2", true).unwrap();
    assert_eq!(engine.snapshot().active_exit_count(), 1);
    engine.set_exit_policy_blocked("px-2", false).unwrap();
    assert_eq!(engine.snapshot().active_exit_count(), 2);

    // M2a: Failed reload due to duplicate vm_ip on routes[1] MUST NOT mutate live px-1!
    let px1 = engine.snapshot().exits.get("px-1").unwrap().clone();
    assert!(!px1.fsm.is_manually_disabled());
    assert!(!px1.tls_probe_required.load(Ordering::Relaxed));
    assert_eq!(px1.upstreams.load().as_slice(), &["1.1.1.1:53"]);

    let bad_dup = Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        dns_upstream: "9.9.9.9:53".to_owned(),
        routes: vec![
            Route {
                vm_ip: "10.30.0.1".to_owned(),
                proxy_url: "socks5h://198.51.100.1:1080".to_owned(),
                proxy_id: Some("px-1".to_owned()),
                manually_disabled: true,
                tls_probe_required: true,
                ..Default::default()
            },
            Route {
                vm_ip: "10.30.0.1".to_owned(), // duplicate vm_ip fails validation!
                proxy_url: "socks5h://198.51.100.2:1080".to_owned(),
                proxy_id: Some("px-2".to_owned()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    assert!(engine.apply_full_config(bad_dup).is_err());
    assert!(
        !px1.fsm.is_manually_disabled(),
        "failed reload must never disable live ExitState"
    );
    assert!(!px1.tls_probe_required.load(Ordering::Relaxed));
    assert_eq!(px1.upstreams.load().as_slice(), &["1.1.1.1:53"]);
    assert_eq!(engine.snapshot().active_exit_count(), 2);

    // M2b: Failed reload due to snapshot persist error MUST NOT mutate live px-1 either!
    let valid_cfg_bad_disk = Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        dns_upstream: "8.8.4.4:53".to_owned(),
        routes: vec![Route {
            vm_ip: "10.30.0.1".to_owned(),
            proxy_url: "socks5h://198.51.100.1:1080".to_owned(),
            proxy_id: Some("px-1".to_owned()),
            manually_disabled: true,
            tls_probe_required: true,
            ..Default::default()
        }],
        ..Default::default()
    };
    assert!(engine.apply_full_config(valid_cfg_bad_disk).is_err());
    assert!(!px1.fsm.is_manually_disabled());
    assert!(!px1.tls_probe_required.load(Ordering::Relaxed));
    assert_eq!(px1.upstreams.load().as_slice(), &["1.1.1.1:53"]);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn half_open_single_flight_and_delta_lease_epoch_zero_fencing() {
    // M6: HALF_OPEN allows strictly ONE concurrent trial; others get `half_open_busy`.
    let cfg = FsmConfig {
        boot_grace_ms: 0,
        degraded_threshold: 1,
        cooldown_threshold: 1,
        quarantine_threshold: 4,
        cooldown_base_ms: 10_000,
        cooldown_max_ms: 60_000,
        ..Default::default()
    };
    let fsm = ExitFsm::new(0, cfg, false, false);
    fsm.record_failure(1_000, FailureKind::Transport, "err1", false);
    assert!(matches!(
        fsm.snapshot().health,
        ExitHealthState::Cooldown { .. }
    ));
    let p1 = fsm
        .check_admissible(12_000)
        .expect("first trial wins HALF_OPEN ticket");
    assert!(p1.acquired_half_open);
    assert_eq!(fsm.snapshot().health, ExitHealthState::HalfOpen);
    assert_eq!(
        fsm.check_admissible(12_001),
        Err("half_open_busy"),
        "concurrent stampede must be blocked while HALF_OPEN probe is in flight"
    );
    // Releasing early ticket permits next trial cleanly (no permanent wedge).
    fsm.release_half_open_ticket();
    let p2 = fsm
        .check_admissible(12_002)
        .expect("released ticket re-acquired");
    assert!(p2.acquired_half_open);
    fsm.record_success(12_005, false);
    assert_eq!(fsm.snapshot().health, ExitHealthState::Healthy);
    assert!(!fsm.snapshot().half_open_probe_in_flight);

    // M7: delta with omitted `lease_epoch == 0` MUST be rejected when fenced (> 0).
    let engine = ProxyEngine::new(Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        config_epoch: 1,
        lease_epoch: 5,
        routes: vec![Route {
            vm_ip: "10.60.0.1".to_owned(),
            proxy_url: "socks5h://198.51.100.1:1080".to_owned(),
            lease_epoch: 5,
            ..Default::default()
        }],
        ..Default::default()
    })
    .unwrap();
    // Upsert with lease_epoch = 0 -> StaleEpoch!
    let err_up = engine
        .apply_delta(RouteDeltaRequest {
            config_epoch: 1,
            lease_epoch: 0,
            upserts: vec![Route {
                vm_ip: "10.60.0.1".to_owned(),
                proxy_url: "socks5h://198.51.100.99:1080".to_owned(),
                lease_epoch: 0,
                ..Default::default()
            }],
            removes: vec![],
            authoritative_sync: false,
        })
        .unwrap_err();
    assert!(
        matches!(err_up, ProxyError::StaleEpoch(_)),
        "got {err_up:?}"
    );
    // Remove with lease_epoch = 0 -> StaleEpoch!
    let err_rm = engine
        .apply_delta(RouteDeltaRequest {
            config_epoch: 1,
            lease_epoch: 0,
            upserts: vec![],
            removes: vec![RouteRemoveSelector {
                vm_ip: Some("10.60.0.1".to_owned()),
                lease_epoch: 0,
                ..Default::default()
            }],
            authoritative_sync: false,
        })
        .unwrap_err();
    assert!(
        matches!(err_rm, ProxyError::StaleEpoch(_)),
        "got {err_rm:?}"
    );

    // Also when top-level lease_epoch is 0 but the individual route has lease_epoch = 7.
    let eng_route_fence = ProxyEngine::new(Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        lease_epoch: 0,
        routes: vec![Route {
            vm_ip: "10.60.0.2".to_owned(),
            proxy_url: "socks5h://198.51.100.2:1080".to_owned(),
            lease_epoch: 7,
            ..Default::default()
        }],
        ..Default::default()
    })
    .unwrap();
    let err_rf = eng_route_fence
        .apply_delta(RouteDeltaRequest {
            config_epoch: 1,
            lease_epoch: 0,
            upserts: vec![],
            removes: vec![RouteRemoveSelector {
                vm_ip: Some("10.60.0.2".to_owned()),
                lease_epoch: 0,
                ..Default::default()
            }],
            authoritative_sync: false,
        })
        .unwrap_err();
    assert!(
        matches!(err_rf, ProxyError::StaleEpoch(_)),
        "got {err_rf:?}"
    );
    assert_eq!(eng_route_fence.snapshot().cfg.routes.len(), 1);
}

#[tokio::test]
async fn explicit_http_connect_fragmented_kin_block_blocked_both_pipelined_and_post_ack() {
    let echo = spawn_echo_server().await;
    let hits = Arc::new(AtomicUsize::new(0));
    let up = spawn_mock_socks5(None, Arc::clone(&hits), None, Some(echo)).await;

    let engine = ProxyEngine::new(Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        listen_http: "127.0.0.1:0".to_owned(),
        explicit_auth_password: Some("pw123".to_owned()),
        oauth_block_sniff_ms: 150,
        routes: vec![Route {
            route_key: Some("c1".to_owned()),
            proxy_url: format!("socks5h://{up}"),
            ..Default::default()
        }],
        ..Default::default()
    })
    .unwrap();
    let dp = start_data_plane(Arc::clone(&engine)).await.unwrap();
    let http_addr = dp.addrs.explicit_http.unwrap();
    let auth_hdr = BASE64_STD.encode(b"c1:pw123");

    // Case A: Pipelined fragmented prefix `"KIN-"` in same packet as CONNECT, then `"BLOCK\n"`.
    // Must be caught BEFORE dialing upstream (`hits == 0`)!
    let mut c1 = TcpStream::connect(http_addr).await.unwrap();
    let req1 = format!(
        "CONNECT 203.0.113.10:443 HTTP/1.1\r\nHost: 203.0.113.10:443\r\nProxy-Authorization: Basic {auth_hdr}\r\n\r\nKIN-"
    );
    c1.write_all(req1.as_bytes()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;
    c1.write_all(b"BLOCK\n").await.unwrap();
    let mut resp1 = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), c1.read_to_end(&mut resp1)).await;
    let resp1_s = String::from_utf8_lossy(&resp1);
    assert!(
        resp1_s.starts_with("HTTP/1.1 403"),
        "expected 403 Forbidden for pipelined fragmented KIN-BLOCK, got {resp1_s:?}"
    );
    assert_eq!(
        hits.load(Ordering::Relaxed),
        0,
        "pipelined fragmented KIN-BLOCK must never dial upstream"
    );

    // Case B: Non-pipelined fragmented `"KIN-"` then `"BLOCK\n"` after `200 Connection Established`.
    // Must close immediately without echoing/forwarding any byte upstream!
    let mut c2 = TcpStream::connect(http_addr).await.unwrap();
    let req2 = format!(
        "CONNECT 203.0.113.10:443 HTTP/1.1\r\nHost: 203.0.113.10:443\r\nProxy-Authorization: Basic {auth_hdr}\r\n\r\n"
    );
    c2.write_all(req2.as_bytes()).await.unwrap();
    let mut head_buf = [0u8; 39];
    c2.read_exact(&mut head_buf).await.unwrap();
    assert!(head_buf.starts_with(b"HTTP/1.1 200"));
    c2.write_all(b"KIN-").await.unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;
    c2.write_all(b"BLOCK\n").await.unwrap();
    let mut tail = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), c2.read_to_end(&mut tail)).await;
    assert!(
        tail.is_empty(),
        "post-ack fragmented KIN-BLOCK must not forward/echo bytes, got {tail:?}"
    );
    assert_eq!(engine.metrics.tcp_oauth_blocked.load(Ordering::Relaxed), 2);

    assert_eq!(dp.shutdown_and_drain(Duration::from_secs(2)).await, 0);
}

#[tokio::test]
async fn minor_guards_debug_redaction_bind_family_udp_tc_and_socks_auth_ver() {
    // 1. Custom Debug redaction hides passwords across ParsedProxyUrl, Route, Config.
    let parsed = ParsedProxyUrl::parse("socks5h://u:TOPSECRET99@198.51.100.1:1080").unwrap();
    assert!(!format!("{parsed:?}").contains("TOPSECRET99"));
    let cfg = Config {
        proxy_url: "socks5h://u:TOPSECRET99@198.51.100.1:1080".to_owned(),
        explicit_auth_password: Some("EXPLICIT_SECRET_88".to_owned()),
        routes: vec![Route {
            vm_ip: "10.0.0.1".to_owned(),
            proxy_url: "http://u:ROUTE_SECRET_77@198.51.100.2:8080".to_owned(),
            explicit_password: Some("PER_ROUTE_PW_66".to_owned()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let dbg = format!("{cfg:?}");
    for secret in [
        "TOPSECRET99",
        "EXPLICIT_SECRET_88",
        "ROUTE_SECRET_77",
        "PER_ROUTE_PW_66",
    ] {
        assert!(!dbg.contains(secret), "Debug leaked secret {secret}: {dbg}");
    }

    // 2. bind_source_ip address-family mismatch fails closed (never falls back to default IP).
    let d_mismatch = ProxyDialer::new(
        "socks5h://[::1]:1080",
        Duration::from_secs(1),
        Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        false,
    )
    .unwrap();
    let merr = d_mismatch
        .dial("example.com:443", None, None)
        .await
        .unwrap_err();
    assert!(merr.to_string().contains("address family"), "got {merr}");

    // 3. UDP DNS truncation sets TC=1 when reply exceeds 512B / EDNS OPT rclass.
    let q_plain = build_dns_query(0x4444, &[("big.example.com.", DNS_TYPE_A)], false, false);
    assert_eq!(proxy_core::udp_max_payload_size(&q_plain), 512);
    let q_edns = build_dns_query(0x4445, &[("big.example.com.", DNS_TYPE_A)], false, true);
    assert_eq!(proxy_core::udp_max_payload_size(&q_edns), 1232);
    let mut big_reply =
        build_dns_a_reply(0x4444, "big.example.com.", Ipv4Addr::new(1, 2, 3, 4), 60);
    big_reply.resize(700, 0);
    let trunc = proxy_core::truncate_dns_udp(big_reply, 512);
    assert!(trunc.len() <= 512);
    let tp = parse_dns_message(&trunc).unwrap();
    assert!(tp.header.tc, "TC bit must be set on truncated UDP reply");
    assert_eq!(tp.header.ancount, 0);

    // 4. SOCKS5 RFC 1929 auth rejects invalid reply version (!= 0x01).
    let ln = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bad_ver_addr = ln.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut c, _)) = ln.accept().await {
            let mut g = [0u8; 4];
            let _ = c.read_exact(&mut g).await;
            let _ = c.write_all(&[0x05, 0x02]).await;
            let mut tmp = [0u8; 64];
            let _ = c.read(&mut tmp).await;
            let _ = c.write_all(&[0x02, 0x00]).await; // bad RFC 1929 version 0x02!
        }
    });
    let d_badv = ProxyDialer::new(
        &format!("socks5h://u:p@{bad_ver_addr}"),
        Duration::from_secs(2),
        None,
        false,
    )
    .unwrap();
    let verr = d_badv
        .dial("example.com:443", None, None)
        .await
        .unwrap_err();
    assert!(verr.to_string().contains("RFC 1929"), "got {verr}");

    // 5. Monotonic SystemClock never goes backwards.
    let sc = proxy_core::SystemClock;
    let t1 = sc.now_ms();
    let t2 = sc.now_ms();
    assert!(t2 >= t1);

    // 6. DomainTable lazy single-IP prune expires queried slot without touching others.
    let dt = DomainTable::new(8);
    dt.observe(
        &build_dns_a_reply(1, "old.test.", Ipv4Addr::new(198, 51, 100, 10), 5),
        1_000,
    );
    dt.observe(
        &build_dns_a_reply(2, "keep.test.", Ipv4Addr::new(198, 51, 100, 11), 5),
        1_000,
    );
    assert_eq!(
        dt.rewrite("198.51.100.10:443", 7_000).unwrap(),
        "198.51.100.10:443"
    );
    assert_eq!(
        dt.len(),
        1,
        "lazy prune removes only queried expired IP slot"
    );
}

#[tokio::test]
async fn probe_pass_cancel_releases_half_open_ticket_for_queued_and_unpolled_tasks() {
    use std::future::Future as _;
    use std::task::{Context, Waker};

    let stall1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stall1_addr = stall1.local_addr().unwrap();
    let stall2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stall2_addr = stall2.local_addr().unwrap();

    let clock = Arc::new(ManualClock::new(1_000));
    let cfg = Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        fsm: FsmConfig {
            boot_grace_ms: 0,
            degraded_threshold: 1,
            cooldown_threshold: 1,
            quarantine_threshold: 5,
            cooldown_base_ms: 1_000,
            cooldown_max_ms: 10_000,
            ..Default::default()
        },
        probe: ProbeConfig {
            enabled: true,
            interval_ms: 1_000,
            timeout_ms: 5_000,
            concurrency: 1,
            jitter_pct: 0,
            default_target: "example.com:443".to_owned(),
            default_tls_sni: "example.com".to_owned(),
        },
        routes: vec![
            Route {
                vm_ip: "10.77.0.1".to_owned(),
                proxy_id: Some("e1".to_owned()),
                proxy_url: format!("socks5h://{stall1_addr}"),
                ..Default::default()
            },
            Route {
                vm_ip: "10.77.0.2".to_owned(),
                proxy_id: Some("e2".to_owned()),
                proxy_url: format!("socks5h://{stall2_addr}"),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let engine = ProxyEngine::with_options(
        cfg,
        EngineOptions {
            clock: clock.clone(),
            ..Default::default()
        },
    )
    .unwrap();

    let snap = engine.snapshot_arc();
    let e1 = snap.exits.get("e1").unwrap().clone();
    let e2 = snap.exits.get("e2").unwrap().clone();
    engine.record_exit_failure(&e1, FailureKind::Transport, "trip1");
    engine.record_exit_failure(&e2, FailureKind::Transport, "trip2");
    assert!(matches!(
        e1.fsm.snapshot().health,
        ExitHealthState::Cooldown { .. }
    ));
    assert!(matches!(
        e2.fsm.snapshot().health,
        ExitHealthState::Cooldown { .. }
    ));

    // Advance past cooldown so both exits transition to HALF_OPEN on probe claim.
    clock.set_ms(5_000);

    // Single poll with concurrency=1:
    // - e1 acquires HALF_OPEN ticket + the sole semaphore permit and is queued in JoinSet (unpolled).
    // - e2 acquires HALF_OPEN ticket and parks at `sem.acquire_owned().await`.
    let mut fut = Box::pin(run_probe_pass(
        &engine,
        ProbeRequest {
            exit_ids: vec!["e1".to_owned(), "e2".to_owned()],
            ..Default::default()
        },
    ));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(fut.as_mut().poll(&mut cx).is_pending());
    assert_eq!(e1.fsm.check_admissible(5_000), Err("half_open_busy"));
    assert_eq!(e2.fsm.check_admissible(5_000), Err("half_open_busy"));

    // Drop the probe pass future BEFORE `e2` obtains the semaphore AND BEFORE `e1` is first polled.
    drop(fut);

    // e2's OwnedHalfOpenGuard MUST drop synchronously upon future cancellation.
    assert!(
        !e2.fsm.snapshot().half_open_probe_in_flight,
        "queued exit must release HALF_OPEN ticket synchronously when run_probe_pass is dropped"
    );
    let p2 = e2
        .fsm
        .check_admissible(5_000)
        .expect("e2 must not wedge in half_open_busy");
    assert!(p2.acquired_half_open);
    e2.fsm.release_half_open_ticket();

    // Yield so Tokio drops the aborted, never-polled JoinSet task for e1.
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    assert!(
        !e1.fsm.snapshot().half_open_probe_in_flight,
        "unpolled JoinSet task must release HALF_OPEN ticket when run_probe_pass is dropped"
    );
    let p1 = e1
        .fsm
        .check_admissible(5_000)
        .expect("e1 must not wedge in half_open_busy");
    assert!(p1.acquired_half_open);
    e1.fsm.release_half_open_ticket();

    drop((stall1, stall2));
}

#[tokio::test]
async fn per_route_overrides_shared_exit_isolation_and_panel_defaults() {
    // 1. Panel `DEFAULT_CONFIG` default alignment (Rule 17 SSOT).
    let probe_def = ProbeConfig::default();
    assert!(!probe_def.enabled, "probe.enabled must default to false");
    assert_eq!(probe_def.interval_ms, 600_000);
    assert_eq!(probe_def.timeout_ms, 8_000);
    let fsm_def = FsmConfig::default();
    assert_eq!(fsm_def.cooldown_threshold, 2);
    assert_eq!(fsm_def.boot_grace_ms, 600_000);

    // 2. Deserialization of Node-translated panel config JSON (including single-exit fail-closed fields).
    let raw_single = r#"{
        "proxy_id": "px-panel-1",
        "proxy_url": "socks5h://127.0.0.1:1080",
        "listen_tcp": "127.0.0.1:0",
        "listen_dns": "127.0.0.1:0",
        "tls_probe_required": true,
        "manually_disabled": true,
        "policy_blocked": true,
        "tenant_id": "user-42",
        "probe": { "enabled": false, "interval_ms": 1800000, "timeout_ms": 5000 },
        "fsm": { "cooldown_threshold": 4, "boot_grace_ms": 300000 }
    }"#;
    let parsed_single: Config = serde_json::from_str(raw_single).unwrap();
    assert!(!parsed_single.probe.enabled);
    assert_eq!(parsed_single.probe.interval_ms, 1_800_000);
    assert_eq!(parsed_single.probe.timeout_ms, 5_000);
    assert_eq!(parsed_single.fsm.cooldown_threshold, 4);
    assert_eq!(parsed_single.fsm.boot_grace_ms, 300_000);
    assert!(parsed_single.tls_probe_required);
    assert!(parsed_single.manually_disabled);
    assert!(parsed_single.policy_blocked);
    assert_eq!(parsed_single.tenant_id.as_deref(), Some("user-42"));
    let eng_single = ProxyEngine::new(parsed_single).unwrap();
    let def_exit = eng_single.snapshot().default_exit.clone().unwrap();
    assert!(def_exit.fsm.is_manually_disabled());
    assert!(
        eng_single
            .snapshot()
            .route_for_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)))
            .unwrap()
            .route_policy_blocked
    );

    // 3. Shared `exit_id` isolation for BOTH `dns_empty_types` and `domain_forward`.
    let echo = spawn_echo_server().await;
    let dns_hits = Arc::new(AtomicUsize::new(0));
    let dns_ln = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dns_addr = dns_ln.local_addr().unwrap();
    let dns_hits_c = Arc::clone(&dns_hits);
    tokio::spawn(async move {
        while let Ok((mut c, _)) = dns_ln.accept().await {
            let hits = Arc::clone(&dns_hits_c);
            tokio::spawn(async move {
                let mut hdr = [0u8; 2];
                if c.read_exact(&mut hdr).await.is_err() {
                    return;
                }
                let mut q = vec![0u8; usize::from(u16::from_be_bytes(hdr))];
                if c.read_exact(&mut q).await.is_err() {
                    return;
                }
                hits.fetch_add(1, Ordering::Relaxed);
                let parsed = parse_dns_message(&q).unwrap();
                let qn = &parsed.questions[0].name_lower;
                let qt = parsed.questions[0].qtype;
                let reply = if qt == DNS_TYPE_A {
                    build_dns_a_reply(parsed.header.id, qn, Ipv4Addr::new(203, 0, 113, 55), 120)
                } else {
                    // Build a minimal NOERROR reply with 1 synthetic RR of the queried type (64/65).
                    let mut out = Vec::new();
                    out.extend_from_slice(&parsed.header.id.to_be_bytes());
                    out.extend_from_slice(&0x8180u16.to_be_bytes());
                    out.extend_from_slice(&1u16.to_be_bytes());
                    out.extend_from_slice(&1u16.to_be_bytes());
                    out.extend_from_slice(&0u16.to_be_bytes());
                    out.extend_from_slice(&0u16.to_be_bytes());
                    encode_dns_name(qn, &mut out).unwrap();
                    out.extend_from_slice(&qt.to_be_bytes());
                    out.extend_from_slice(&1u16.to_be_bytes());
                    encode_dns_name(qn, &mut out).unwrap();
                    out.extend_from_slice(&qt.to_be_bytes());
                    out.extend_from_slice(&1u16.to_be_bytes());
                    out.extend_from_slice(&120u32.to_be_bytes());
                    out.extend_from_slice(&3u16.to_be_bytes());
                    out.extend_from_slice(&[0x00, 0x01, 0x00]);
                    out
                };
                let mut frame = Vec::with_capacity(2 + reply.len());
                frame.extend_from_slice(&(reply.len() as u16).to_be_bytes());
                frame.extend_from_slice(&reply);
                let _ = c.write_all(&frame).await;
            });
        }
    });

    let socks_hits = Arc::new(AtomicUsize::new(0));
    let seen_targets = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
    let socks_dns = spawn_mock_socks5(
        None,
        Arc::clone(&socks_hits),
        Some(Arc::clone(&seen_targets)),
        Some(dns_addr),
    )
    .await;
    let socks_tcp = spawn_mock_socks5(
        None,
        Arc::clone(&socks_hits),
        Some(Arc::clone(&seen_targets)),
        Some(echo),
    )
    .await;

    // Routes A, B, C share the exact same `exit_id` ("px-shared-dns").
    let ip_a = IpAddr::V4(Ipv4Addr::new(10, 88, 0, 1));
    let ip_b = IpAddr::V4(Ipv4Addr::new(10, 88, 0, 2));
    let ip_c = IpAddr::V4(Ipv4Addr::new(10, 88, 0, 3));
    let dns_engine = ProxyEngine::new(Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        dns_upstream: dns_addr.to_string(),
        // Top-level blocks HTTPS (65) only; routes override independently.
        dns_empty_types: vec![65],
        domain_forward: false,
        allow_loopback_targets: true,
        routes: vec![
            Route {
                vm_ip: ip_a.to_string(),
                proxy_id: Some("px-shared-dns".to_owned()),
                proxy_url: format!("socks5h://{socks_dns}"),
                domain_forward: Some(true),
                dns_empty_types: Some(vec![64, 65]),
                ..Default::default()
            },
            Route {
                vm_ip: ip_b.to_string(),
                proxy_id: Some("px-shared-dns".to_owned()),
                proxy_url: format!("socks5h://{socks_dns}"),
                domain_forward: Some(false),
                dns_empty_types: Some(vec![]), // explicitly opts OUT of top-level [65]
                ..Default::default()
            },
            Route {
                vm_ip: ip_c.to_string(),
                proxy_id: Some("px-shared-dns".to_owned()),
                proxy_url: format!("socks5h://{socks_dns}"),
                // None => inherits top-level domain_forward=false, dns_empty_types=[65].
                ..Default::default()
            },
        ],
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        dns_engine.snapshot().exits.len(),
        1,
        "all 3 routes share 1 ExitState"
    );

    // B populates cache for HTTPS (65) on `shared.example.`; A must STILL get empty reply (evaluated BEFORE cache).
    let q_https = build_dns_query(0x5101, &[("shared.example.", 65)], false, false);
    let rb =
        parse_dns_message(&dns_engine.resolve_dns(&q_https, Some(ip_b)).await.unwrap()).unwrap();
    assert_eq!(rb.header.rcode, DNS_RCODE_NOERROR);
    assert_eq!(rb.header.ancount, 1, "route B explicitly allows HTTPS (65)");

    let ra =
        parse_dns_message(&dns_engine.resolve_dns(&q_https, Some(ip_a)).await.unwrap()).unwrap();
    assert_eq!(ra.header.rcode, DNS_RCODE_NOERROR);
    assert_eq!(
        ra.header.ancount, 0,
        "route A must empty HTTPS (65) even after route B warmed shared cache"
    );

    // C inherits top-level [65]: HTTPS (65) empty, SVCB (64) allowed; A blocks SVCB (64).
    let rc_https =
        parse_dns_message(&dns_engine.resolve_dns(&q_https, Some(ip_c)).await.unwrap()).unwrap();
    assert_eq!(
        rc_https.header.ancount, 0,
        "route C inherits top-level [65]"
    );
    let q_svcb = build_dns_query(0x5102, &[("shared.example.", 64)], false, false);
    let rc_svcb =
        parse_dns_message(&dns_engine.resolve_dns(&q_svcb, Some(ip_c)).await.unwrap()).unwrap();
    assert_eq!(rc_svcb.header.ancount, 1, "route C allows SVCB (64)");
    let ra_svcb =
        parse_dns_message(&dns_engine.resolve_dns(&q_svcb, Some(ip_a)).await.unwrap()).unwrap();
    assert_eq!(ra_svcb.header.ancount, 0, "route A blocks SVCB (64)");

    // Reverse order: A queries cold HTTPS (65) first (empty, never cached); B still gets upstream answer.
    let q_cold = build_dns_query(0x5103, &[("cold.example.", 65)], false, false);
    assert_eq!(
        parse_dns_message(&dns_engine.resolve_dns(&q_cold, Some(ip_a)).await.unwrap())
            .unwrap()
            .header
            .ancount,
        0
    );
    assert_eq!(
        parse_dns_message(&dns_engine.resolve_dns(&q_cold, Some(ip_b)).await.unwrap())
            .unwrap()
            .header
            .ancount,
        1
    );

    // Domain-forward DNS observe isolation on shared exit:
    // B (`domain_forward: false`) queries `other.test.` -> 203.0.113.55; must NOT populate shared domain_table.
    let q_other = build_dns_query(0x5104, &[("other.test.", DNS_TYPE_A)], false, false);
    let _ = dns_engine.resolve_dns(&q_other, Some(ip_b)).await.unwrap();
    let shared_exit = dns_engine
        .snapshot()
        .exits
        .get("px-shared-dns")
        .unwrap()
        .clone();
    assert_eq!(
        shared_exit.domain_table.len(),
        0,
        "route with domain_forward=false must not populate shared exit domain_table"
    );
    // A (`domain_forward: true`) queries `api.test.` -> 203.0.113.55; observes cleanly without ambiguity.
    let q_api = build_dns_query(0x5105, &[("api.test.", DNS_TYPE_A)], false, false);
    let _ = dns_engine.resolve_dns(&q_api, Some(ip_a)).await.unwrap();
    assert_eq!(shared_exit.domain_table.len(), 1);

    // TCP rewrite isolation on shared exit: A rewrites 203.0.113.55:80 -> api.test:80; B keeps literal IP.
    let tcp_engine = ProxyEngine::new(Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        domain_forward: false,
        routes: vec![
            Route {
                vm_ip: ip_a.to_string(),
                proxy_id: Some("px-shared-tcp".to_owned()),
                proxy_url: format!("socks5h://{socks_tcp}"),
                domain_forward: Some(true),
                ..Default::default()
            },
            Route {
                vm_ip: ip_b.to_string(),
                proxy_id: Some("px-shared-tcp".to_owned()),
                proxy_url: format!("socks5h://{socks_tcp}"),
                domain_forward: Some(false),
                ..Default::default()
            },
        ],
        ..Default::default()
    })
    .unwrap();
    let tcp_exit = tcp_engine
        .snapshot()
        .exits
        .get("px-shared-tcp")
        .unwrap()
        .clone();
    tcp_exit.domain_table.observe(
        &build_dns_a_reply(1, "api.test.", Ipv4Addr::new(203, 0, 113, 55), 120),
        tcp_engine.clock.now_ms(),
    );
    seen_targets.lock().clear();

    for (src, expected_target) in [(ip_a, "api.test:80"), (ip_b, "203.0.113.55:80")] {
        let (mut cli, srv) = tcp_pair().await;
        let eng_c = Arc::clone(&tcp_engine);
        let h =
            tokio::spawn(
                async move { forward_tcp_direct(&eng_c, srv, src, "203.0.113.55:80").await },
            );
        cli.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        cli.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
        drop(cli);
        let _ = h.await.unwrap();
        let last = seen_targets.lock().last().cloned().unwrap();
        assert_eq!(last, expected_target, "src={src} dial target mismatch");
    }
}

#[tokio::test]
async fn default_dns_upstreams_include_domain_doh_and_fallback_when_socks5_refuses_ip_connect() {
    let default_upstreams = Config::default().resolved_dns_upstreams();
    assert_eq!(
        default_upstreams,
        vec![
            "https://1.1.1.1/dns-query",
            "https://8.8.8.8/dns-query",
            "8.8.8.8:53",
            "1.1.1.1:53",
            "https://cloudflare-dns.com/dns-query",
            "https://dns.google/dns-query",
        ]
    );

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cert = rustls_pki_types::CertificateDer::from(TEST_CERT_DER.to_vec());
    let key = rustls_pki_types::PrivateKeyDer::Pkcs8(rustls_pki_types::PrivatePkcs8KeyDer::from(
        TEST_KEY_DER.to_vec(),
    ));
    let srv_cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(srv_cfg));

    let doh_ln = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let doh_addr = doh_ln.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = doh_ln.accept().await {
            let acc = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut c) = acc.accept(tcp).await else {
                    return;
                };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 2048];
                let head_end = loop {
                    let Ok(n) = c.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                let cl: usize = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                let mut body = buf[head_end..].to_vec();
                while body.len() < cl {
                    let Ok(n) = c.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    body.extend_from_slice(&tmp[..n]);
                }
                let parsed = parse_dns_message(&body[..cl]).unwrap();
                let reply = build_dns_a_reply(
                    parsed.header.id,
                    &parsed.questions[0].name_lower,
                    Ipv4Addr::new(198, 51, 100, 99),
                    120,
                );
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/dns-message\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    reply.len()
                );
                let _ = c.write_all(hdr.as_bytes()).await;
                let _ = c.write_all(&reply).await;
            });
        }
    });

    // Mock SOCKS5 proxy that rejects all raw IP-literal CONNECTs (ATYP 0x01/0x04 -> reply 0x05)
    // and only forwards ATYP 0x03 domain CONNECTs to the DoH listener.
    let socks_ln = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let socks_addr = socks_ln.local_addr().unwrap();
    let ip_refusals = Arc::new(AtomicUsize::new(0));
    let domain_hits = Arc::new(AtomicUsize::new(0));
    let ip_ref_c = Arc::clone(&ip_refusals);
    let dom_hit_c = Arc::clone(&domain_hits);
    tokio::spawn(async move {
        while let Ok((mut c, _)) = socks_ln.accept().await {
            let ip_ref = Arc::clone(&ip_ref_c);
            let dom_hit = Arc::clone(&dom_hit_c);
            tokio::spawn(async move {
                let mut g = [0u8; 2];
                if c.read_exact(&mut g).await.is_err() {
                    return;
                }
                let mut methods = vec![0u8; usize::from(g[1])];
                if c.read_exact(&mut methods).await.is_err() {
                    return;
                }
                if c.write_all(&[0x05, 0x00]).await.is_err() {
                    return;
                }
                let mut hdr = [0u8; 4];
                if c.read_exact(&mut hdr).await.is_err() {
                    return;
                }
                match hdr[3] {
                    0x01 => {
                        let mut skip = [0u8; 6];
                        let _ = c.read_exact(&mut skip).await;
                        ip_ref.fetch_add(1, Ordering::Relaxed);
                        let _ = c
                            .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                            .await;
                    }
                    0x03 => {
                        let mut len = [0u8; 1];
                        if c.read_exact(&mut len).await.is_err() {
                            return;
                        }
                        let mut name = vec![0u8; usize::from(len[0])];
                        if c.read_exact(&mut name).await.is_err() {
                            return;
                        }
                        let mut pbuf = [0u8; 2];
                        if c.read_exact(&mut pbuf).await.is_err() {
                            return;
                        }
                        if name.as_slice() != b"localhost" {
                            let _ = c
                                .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                                .await;
                            return;
                        }
                        dom_hit.fetch_add(1, Ordering::Relaxed);
                        let Ok(mut up) = tokio::net::TcpStream::connect(doh_addr).await else {
                            let _ = c
                                .write_all(&[0x05, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                                .await;
                            return;
                        };
                        let _ = c
                            .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
                            .await;
                        let _ = tokio::io::copy_bidirectional(&mut c, &mut up).await;
                    }
                    _ => {}
                }
            });
        }
    });

    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(rustls_pki_types::CertificateDer::from(TEST_CA_DER.to_vec()))
        .unwrap();
    let engine = ProxyEngine::with_options(
        Config {
            listen_tcp: "127.0.0.1:0".to_owned(),
            proxy_url: format!("socks5://{socks_addr}"),
            dns_upstream: format!(
                "https://1.1.1.1/dns-query,1.1.1.1:53,https://localhost:{}/dns-query",
                doh_addr.port()
            ),
            allow_loopback_targets: true,
            ..Default::default()
        },
        EngineOptions {
            tls_roots: Some(roots),
            ..Default::default()
        },
    )
    .unwrap();
    let q = build_dns_query(
        0x6202,
        &[("domain-doh.example.com.", DNS_TYPE_A)],
        false,
        false,
    );
    let r = engine.resolve_dns(&q, None).await.unwrap();
    let p = parse_dns_message(&r).unwrap();
    assert_eq!(p.header.id, 0x6202);
    assert_eq!(p.answers.len(), 1);
    assert_eq!(
        ip_refusals.load(Ordering::Relaxed),
        2,
        "expected both IP-literal upstreams to be rejected with SOCKS5 0x05"
    );
    assert_eq!(
        domain_hits.load(Ordering::Relaxed),
        1,
        "expected fallback to hostname DoH via ATYP 0x03"
    );
}

// ---------- Sole exit: recover quickly after the upstream proxy comes back ----------

const PROXY_UP: u8 = 0;
/// Accept and close before answering (upstream down / relay mode `early eof`).
const PROXY_DOWN: u8 = 1;
/// HTTP 407, or SOCKS5 "no acceptable auth method".
const PROXY_DENY: u8 = 2;
/// Hold the handshake until `release` gets a permit, then close (blackhole).
const PROXY_HANG: u8 = 3;

struct SwitchProxy {
    addr: SocketAddr,
    mode: Arc<AtomicU8>,
    hits: Arc<AtomicUsize>,
    release: Arc<tokio::sync::Semaphore>,
}

impl SwitchProxy {
    fn set(&self, mode: u8) {
        self.mode.store(mode, Ordering::SeqCst);
    }
    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
    async fn wait_hits(&self, want: usize) {
        while self.hits() < want {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

/// One proxy answering both SOCKS5 and HTTP CONNECT; a successful tunnel echoes.
async fn spawn_switch_proxy() -> SwitchProxy {
    let ln = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = SwitchProxy {
        addr: ln.local_addr().unwrap(),
        mode: Arc::new(AtomicU8::new(PROXY_UP)),
        hits: Arc::new(AtomicUsize::new(0)),
        release: Arc::new(tokio::sync::Semaphore::new(0)),
    };
    let (mode, hits, release) = (
        Arc::clone(&proxy.mode),
        Arc::clone(&proxy.hits),
        Arc::clone(&proxy.release),
    );
    tokio::spawn(async move {
        while let Ok((mut c, _)) = ln.accept().await {
            let now = mode.load(Ordering::SeqCst);
            hits.fetch_add(1, Ordering::SeqCst);
            let release = Arc::clone(&release);
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let Ok(n) = c.read(&mut buf).await else {
                    return;
                };
                if n == 0 || now == PROXY_DOWN {
                    return;
                }
                if now == PROXY_HANG {
                    if let Ok(permit) = release.acquire().await {
                        permit.forget();
                    }
                    return;
                }
                if buf[0] == 0x05 {
                    if now == PROXY_DENY {
                        let _ = c.write_all(&[0x05, 0xff]).await;
                        return;
                    }
                    let _ = c.write_all(&[0x05, 0x00]).await;
                    if !matches!(c.read(&mut buf).await, Ok(n) if n > 0) {
                        return;
                    }
                    let _ = c
                        .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 1])
                        .await;
                } else if now == PROXY_DENY {
                    let _ = c
                        .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n")
                        .await;
                    return;
                } else {
                    let _ = c.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await;
                }
                let (mut r, mut w) = c.split();
                let _ = tokio::io::copy(&mut r, &mut w).await;
            });
        }
    });
    proxy
}

fn sole_engine(proxy_url: String, clock: &Arc<ManualClock>, fsm: FsmConfig) -> Arc<ProxyEngine> {
    ProxyEngine::with_options(
        Config {
            listen_tcp: "127.0.0.1:0".to_owned(),
            proxy_url,
            allow_loopback_targets: true,
            fsm,
            ..Default::default()
        },
        EngineOptions {
            clock: Arc::clone(clock) as Arc<dyn proxy_core::Clock>,
            ..Default::default()
        },
    )
    .unwrap()
}

/// One transparent client connection; `Ok` only if bytes made it through the tunnel and back.
async fn connect_from(engine: &Arc<ProxyEngine>, src: [u8; 4]) -> Result<(), ProxyError> {
    let (mut client, server) = tcp_pair().await;
    let engine = Arc::clone(engine);
    let task = tokio::spawn(async move {
        forward_tcp_direct(&engine, server, IpAddr::from(src), "203.0.113.10:80").await
    });
    let _ = client.write_all(b"ping").await;
    let mut pong = [0u8; 4];
    let echoed = client.read_exact(&mut pong).await.is_ok();
    drop(client);
    let res = task.await.unwrap();
    if echoed {
        return Ok(());
    }
    res
}

async fn connect(engine: &Arc<ProxyEngine>) -> Result<(), ProxyError> {
    connect_from(engine, [10, 0, 0, 1]).await
}

fn only_exit(engine: &Arc<ProxyEngine>) -> Arc<proxy_core::ExitState> {
    engine.snapshot().exits.values().next().unwrap().clone()
}

#[tokio::test]
async fn sole_exit_is_usable_one_second_after_outage_407_or_socks_auth_failure_ends() {
    for (scheme, broken) in [
        ("http", PROXY_DOWN),
        ("http", PROXY_DENY),
        ("socks5h", PROXY_DENY),
        ("socks5h", PROXY_DOWN),
    ] {
        let proxy = spawn_switch_proxy().await;
        let clock = Arc::new(ManualClock::new(100_000));
        let engine = sole_engine(
            format!("{scheme}://{}", proxy.addr),
            &clock,
            FsmConfig::default(),
        );
        connect(&engine).await.unwrap();

        proxy.set(broken);
        // Twenty minutes of steady traffic, enough to reach every old penalty tier.
        for _ in 0..120 {
            assert!(connect(&engine).await.is_err());
            clock.advance(Duration::from_secs(10));
        }
        proxy.set(PROXY_UP);
        clock.advance(Duration::from_secs(1));
        connect(&engine)
            .await
            .unwrap_or_else(|e| panic!("{scheme} mode {broken}: still refused: {e}"));
        assert_eq!(
            only_exit(&engine).fsm.snapshot().health,
            ExitHealthState::Healthy
        );
    }
}

#[tokio::test]
async fn sole_exit_retries_about_once_a_second_while_down() {
    let proxy = spawn_switch_proxy().await;
    let clock = Arc::new(ManualClock::new(100_000));
    let engine = sole_engine(
        format!("http://{}", proxy.addr),
        &clock,
        FsmConfig::default(),
    );
    proxy.set(PROXY_DOWN);
    assert!(connect(&engine).await.is_err());
    assert!(connect(&engine).await.is_err());

    let before = proxy.hits();
    // 100 requests over 10 seconds of clock time.
    for _ in 0..100 {
        assert!(connect(&engine).await.is_err());
        clock.advance(Duration::from_millis(100));
    }
    let attempts = proxy.hits() - before;
    assert!((8..=11).contains(&attempts), "attempts = {attempts}");
}

#[tokio::test]
async fn sole_exit_counts_a_concurrent_burst_once_and_ignores_late_failures() {
    let proxy = spawn_switch_proxy().await;
    let clock = Arc::new(ManualClock::new(100_000));
    let engine = sole_engine(
        format!("http://{}", proxy.addr),
        &clock,
        FsmConfig::default(),
    );
    proxy.set(PROXY_HANG);
    let burst: Vec<_> = (0..8)
        .map(|_| {
            let engine = Arc::clone(&engine);
            tokio::spawn(async move { connect(&engine).await })
        })
        .collect();
    proxy.wait_hits(8).await;
    proxy.release.add_permits(8);
    for task in burst {
        assert!(task.await.unwrap().is_err());
    }
    let snap = only_exit(&engine).fsm.snapshot();
    assert_eq!(snap.consecutive_failures, 1, "one outage round: {snap:?}");
    assert_eq!(snap.health, ExitHealthState::Degraded);

    // A request admitted before the upstream recovered fails after another one succeeded.
    let late = {
        let engine = Arc::clone(&engine);
        tokio::spawn(async move { connect(&engine).await })
    };
    proxy.wait_hits(9).await;
    proxy.set(PROXY_UP);
    connect(&engine).await.unwrap();
    proxy.release.add_permits(1);
    assert!(late.await.unwrap().is_err());
    let snap = only_exit(&engine).fsm.snapshot();
    assert_eq!(snap.health, ExitHealthState::Healthy, "{snap:?}");
    assert_eq!(snap.consecutive_failures, 0);
}

#[tokio::test]
async fn sole_exit_hanging_retry_does_not_hold_back_the_next_one() {
    let proxy = spawn_switch_proxy().await;
    let clock = Arc::new(ManualClock::new(100_000));
    let engine = sole_engine(
        format!("http://{}", proxy.addr),
        &clock,
        FsmConfig::default(),
    );
    proxy.set(PROXY_DOWN);
    assert!(connect(&engine).await.is_err());
    assert!(connect(&engine).await.is_err());

    proxy.set(PROXY_HANG);
    clock.advance(Duration::from_secs(1));
    let hanging = {
        let engine = Arc::clone(&engine);
        tokio::spawn(async move { connect(&engine).await })
    };
    tokio::time::timeout(Duration::from_secs(5), proxy.wait_hits(3))
        .await
        .expect("retry must reach the upstream one second after the failure");
    proxy.set(PROXY_UP);
    clock.advance(Duration::from_secs(1));
    connect(&engine).await.unwrap();
    hanging.abort();
}

#[tokio::test]
async fn sole_exit_keeps_tls_disable_policy_and_panel_thresholds() {
    let proxy = spawn_switch_proxy().await;
    let url = format!("http://{}", proxy.addr);
    let clock = Arc::new(ManualClock::new(100_000));

    let tls = sole_engine(url.clone(), &clock, FsmConfig::default());
    tls.record_exit_failure(&only_exit(&tls), FailureKind::TlsVerifyFailed, "bad cert");

    let disabled = sole_engine(url.clone(), &clock, FsmConfig::default());
    only_exit(&disabled).fsm.manual_disable(clock.now_ms());

    let blocked = sole_engine(url.clone(), &clock, FsmConfig::default());
    only_exit(&blocked).fsm.set_policy_blocked(true);

    clock.advance(Duration::from_secs(3_600));
    for (engine, want) in [
        (&tls, "quarantined"),
        (&disabled, "manually_disabled"),
        (&blocked, "policy_blocked"),
    ] {
        match connect(engine).await {
            Err(ProxyError::ExitUnavailable { reason, .. }) => assert_eq!(reason, want),
            other => panic!("expected {want}, got {other:?}"),
        }
    }
    assert_eq!(proxy.hits(), 0);

    // Panel `max_failures` = 3 and `boot_grace_min` = 10 keep their meaning.
    let panel = sole_engine(
        url,
        &clock,
        FsmConfig {
            cooldown_threshold: 3,
            boot_grace_ms: 600_000,
            ..Default::default()
        },
    );
    let exit = only_exit(&panel);
    for _ in 0..5 {
        panel.record_exit_failure(&exit, FailureKind::Timeout, "within boot grace");
    }
    assert_eq!(exit.fsm.snapshot().consecutive_failures, 0);
    // Those timeouts pace attempts until something gets through.
    panel.record_exit_success(&exit, false);
    panel.record_exit_failure(&exit, FailureKind::Transport, "1");
    panel.record_exit_failure(&exit, FailureKind::Transport, "2");
    assert!(exit.fsm.check_admissible(clock.now_ms()).is_ok());
    panel.record_exit_failure(&exit, FailureKind::Transport, "3");
    assert_eq!(exit.fsm.check_admissible(clock.now_ms()), Err("cooldown"));
}

#[tokio::test]
async fn sole_exit_rules_follow_the_exit_count_across_reloads() {
    let a = spawn_switch_proxy().await;
    let b = spawn_switch_proxy().await;
    let route = |ip: &str, id: &str, p: &SwitchProxy| Route {
        vm_ip: ip.to_owned(),
        proxy_url: format!("http://{}", p.addr),
        proxy_id: Some(id.to_owned()),
        ..Default::default()
    };
    let cfg = |routes: Vec<Route>| Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        allow_loopback_targets: true,
        routes,
        ..Default::default()
    };
    let one = vec![route("10.0.0.1", "a", &a)];
    let two = vec![route("10.0.0.1", "a", &a), route("10.0.0.2", "b", &b)];
    let clock = Arc::new(ManualClock::new(100_000));
    let engine = ProxyEngine::with_options(
        cfg(two.clone()),
        EngineOptions {
            clock: Arc::clone(&clock) as Arc<dyn proxy_core::Clock>,
            ..Default::default()
        },
    )
    .unwrap();

    // Two exits: a 407 stays quarantined until an operator acts.
    a.set(PROXY_DENY);
    assert!(connect(&engine).await.is_err());
    a.set(PROXY_UP);
    clock.advance(Duration::from_secs(3_600));
    assert!(connect(&engine).await.is_err());

    // Down to one exit: the same quarantined exit is retried and recovers.
    engine.apply_full_config(cfg(one)).unwrap();
    connect(&engine).await.unwrap();

    // Sole exit in an auth cooldown, then back to two exits: the old rules apply again.
    a.set(PROXY_DENY);
    assert!(connect(&engine).await.is_err());
    assert!(connect(&engine).await.is_err());
    engine.apply_full_config(cfg(two)).unwrap();
    clock.advance(Duration::from_secs(30));
    assert!(connect(&engine).await.is_err());
    a.set(PROXY_UP);
    clock.advance(Duration::from_secs(3_600));
    assert!(connect(&engine).await.is_err());
}

#[tokio::test]
async fn sole_exit_dns_traffic_is_rate_limited_and_cache_hits_keep_the_retry_slot() {
    // Transport failures on the DNS path are not counted, but a failed retry still spends the slot.
    let proxy = spawn_switch_proxy().await;
    let clock = Arc::new(ManualClock::new(100_000));
    let engine = sole_engine(
        format!("socks5h://{}", proxy.addr),
        &clock,
        FsmConfig::default(),
    );
    proxy.set(PROXY_DOWN);
    assert!(connect(&engine).await.is_err());
    assert!(connect(&engine).await.is_err());
    clock.advance(Duration::from_secs(1));
    let q = build_dns_query(0x1111, &[("example.com.", DNS_TYPE_A)], false, false);
    assert!(engine.resolve_dns(&q, None).await.is_err());
    let after_first = proxy.hits();
    for _ in 0..10 {
        assert!(engine.resolve_dns(&q, None).await.is_err());
    }
    assert_eq!(proxy.hits(), after_first);

    // A cached answer does not reach the upstream, so it must not spend the retry slot.
    let dns_srv = spawn_mock_dns_tcp(
        Ipv4Addr::new(198, 51, 100, 46),
        120,
        Duration::ZERO,
        Arc::new(AtomicUsize::new(0)),
    )
    .await;
    let socks = spawn_mock_socks5(None, Arc::new(AtomicUsize::new(0)), None, None).await;
    let engine = ProxyEngine::with_options(
        Config {
            listen_tcp: "127.0.0.1:0".to_owned(),
            proxy_url: format!("socks5h://{socks}"),
            dns_upstream: dns_srv.to_string(),
            allow_loopback_targets: true,
            ..Default::default()
        },
        EngineOptions {
            clock: Arc::clone(&clock) as Arc<dyn proxy_core::Clock>,
            ..Default::default()
        },
    )
    .unwrap();
    engine.resolve_dns(&q, None).await.unwrap();
    let exit = only_exit(&engine);
    engine.record_exit_failure(&exit, FailureKind::Transport, "1");
    engine.record_exit_failure(&exit, FailureKind::Transport, "2");
    clock.advance(Duration::from_secs(1));
    engine.resolve_dns(&q, None).await.unwrap();
    // Engine metrics, not the mock's hit count: a port another test just closed can be handed
    // to this mock, and that test's queries then land here.
    assert_eq!(
        engine.metrics.dns_cache_hits.load(Ordering::Relaxed),
        1,
        "served from cache"
    );

    // The retry slot is still free; a successful uncached query restores the exit.
    let mut padded = build_dns_query(0x1112, &[("example.org.", DNS_TYPE_A)], false, true);
    padded.truncate(padded.len() - 2);
    padded.extend_from_slice(&[0, 5, 0, 12, 0, 1, 0]);
    engine.resolve_dns(&padded, None).await.unwrap();
    assert_eq!(exit.fsm.snapshot().health, ExitHealthState::Healthy);
}

#[tokio::test]
async fn sole_exit_is_restored_by_a_successful_stale_dns_refresh() {
    // A stale cache hit takes the retry slot, so its background refresh must report back.
    let dns_srv = spawn_mock_dns_tcp(
        Ipv4Addr::new(198, 51, 100, 47),
        1,
        Duration::ZERO,
        Arc::new(AtomicUsize::new(0)),
    )
    .await;
    let socks = spawn_mock_socks5(None, Arc::new(AtomicUsize::new(0)), None, None).await;
    let clock = Arc::new(ManualClock::new(100_000));
    let engine = ProxyEngine::with_options(
        Config {
            listen_tcp: "127.0.0.1:0".to_owned(),
            proxy_url: format!("socks5h://{socks}"),
            dns_upstream: dns_srv.to_string(),
            allow_loopback_targets: true,
            ..Default::default()
        },
        EngineOptions {
            clock: Arc::clone(&clock) as Arc<dyn proxy_core::Clock>,
            ..Default::default()
        },
    )
    .unwrap();
    let q = build_dns_query(0x1113, &[("example.net.", DNS_TYPE_A)], false, false);
    engine.resolve_dns(&q, None).await.unwrap();
    let exit = only_exit(&engine);
    engine.record_exit_failure(&exit, FailureKind::Transport, "1");
    engine.record_exit_failure(&exit, FailureKind::Transport, "2");

    clock.advance(Duration::from_secs(600));
    engine.resolve_dns(&q, None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while exit.fsm.snapshot().health != ExitHealthState::Healthy {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("successful refresh must restore the sole exit");
    // Engine metrics for the same reason as in the cache-hit test above.
    assert_eq!(
        engine.metrics.dns_cache_stale_hits.load(Ordering::Relaxed),
        1
    );
}

#[tokio::test]
async fn sole_exit_paces_attempts_after_repeated_boot_grace_timeouts_without_penalising() {
    let proxy = spawn_switch_proxy().await;
    let clock = Arc::new(ManualClock::new(100_000));
    // Default boot grace is 10 minutes and `max_failures` 2.
    let engine = ProxyEngine::with_options(
        Config {
            listen_tcp: "127.0.0.1:0".to_owned(),
            proxy_url: format!("http://{}", proxy.addr),
            allow_loopback_targets: true,
            dial_timeout_ms: 2_000,
            ..Default::default()
        },
        EngineOptions {
            clock: Arc::clone(&clock) as Arc<dyn proxy_core::Clock>,
            ..Default::default()
        },
    )
    .unwrap();
    let exit = only_exit(&engine);
    let admitted = |n: usize| {
        (0..n)
            .filter(|_| exit.fsm.check_admissible(clock.now_ms()).is_ok())
            .count()
    };

    // One concurrent batch of dial timeouts is one round: not paced yet.
    proxy.set(PROXY_HANG);
    let batch: Vec<_> = (0..4)
        .map(|_| {
            let engine = Arc::clone(&engine);
            tokio::spawn(async move { connect(&engine).await })
        })
        .collect();
    for task in batch {
        let err = task.await.unwrap().unwrap_err();
        assert!(err.is_timeout(), "got {err:?}");
    }
    assert_eq!(proxy.hits(), 4);
    assert_eq!(admitted(3), 3);

    // A success in between resets the count.
    proxy.set(PROXY_UP);
    connect(&engine).await.unwrap();
    engine.record_exit_failure(&exit, FailureKind::Timeout, "slow target");
    assert_eq!(admitted(3), 3);

    // Second consecutive round: paced to one attempt, state and counters untouched.
    let before = exit.fsm.snapshot().health;
    engine.record_exit_failure(&exit, FailureKind::Timeout, "upstream silent");
    let snap = exit.fsm.snapshot();
    assert_eq!(snap.consecutive_failures, 0);
    assert_eq!(snap.health, before);
    assert_eq!(snap.last_error.as_deref(), Some("upstream silent"));
    assert!(exit.fsm.is_active());

    clock.advance(Duration::from_secs(1));
    proxy.set(PROXY_HANG);
    let hits = proxy.hits();
    let hanging = {
        let engine = Arc::clone(&engine);
        tokio::spawn(async move { connect(&engine).await })
    };
    proxy.wait_hits(hits + 1).await;
    for _ in 0..8 {
        match connect(&engine).await {
            Err(ProxyError::ExitUnavailable { reason, .. }) => assert_eq!(reason, "cooldown"),
            other => panic!("expected cooldown, got {other:?}"),
        }
    }
    assert_eq!(proxy.hits(), hits + 1);

    proxy.set(PROXY_UP);
    clock.advance(Duration::from_secs(1));
    connect(&engine).await.unwrap();
    connect(&engine).await.unwrap();
    hanging.abort();
}

#[tokio::test]
async fn boot_grace_pacing_survives_the_end_of_grace_and_is_off_with_two_exits() {
    let clock = Arc::new(ManualClock::new(100_000));
    let fsm = FsmConfig {
        boot_grace_ms: 5_000,
        ..Default::default()
    };
    let engine = sole_engine("http://127.0.0.1:1".to_owned(), &clock, fsm);
    let exit = only_exit(&engine);
    clock.advance(Duration::from_millis(4_500));
    engine.record_exit_failure(&exit, FailureKind::Timeout, "1");
    engine.record_exit_failure(&exit, FailureKind::Timeout, "2");

    // Grace ends while paced: still one attempt per second, no extra penalty, nothing carried.
    clock.advance(Duration::from_secs(1));
    assert!(exit.fsm.check_admissible(clock.now_ms()).is_ok());
    assert!(exit.fsm.check_admissible(clock.now_ms()).is_err());
    engine.record_exit_failure(&exit, FailureKind::Timeout, "3");
    assert_eq!(exit.fsm.snapshot().consecutive_failures, 1);
    assert_eq!(exit.fsm.snapshot().health, ExitHealthState::Degraded);

    let two = ProxyEngine::with_options(
        Config {
            listen_tcp: "127.0.0.1:0".to_owned(),
            routes: [("10.0.0.1", "a"), ("10.0.0.2", "b")]
                .map(|(ip, id)| Route {
                    vm_ip: ip.to_owned(),
                    proxy_url: "http://198.51.100.1:8080".to_owned(),
                    proxy_id: Some(id.to_owned()),
                    ..Default::default()
                })
                .to_vec(),
            ..Default::default()
        },
        EngineOptions {
            clock: Arc::clone(&clock) as Arc<dyn proxy_core::Clock>,
            ..Default::default()
        },
    )
    .unwrap();
    let a = two.snapshot().exits.get("a").unwrap().clone();
    for _ in 0..5 {
        two.record_exit_failure(&a, FailureKind::Timeout, "within boot grace");
    }
    assert_eq!(a.fsm.snapshot().consecutive_failures, 0);
    for _ in 0..3 {
        assert!(a.fsm.check_admissible(clock.now_ms()).is_ok());
    }
}

#[tokio::test]
async fn sole_exit_uncached_dns_success_resets_the_boot_grace_timeout_count() {
    let dns_srv = spawn_mock_dns_tcp(
        Ipv4Addr::new(198, 51, 100, 48),
        120,
        Duration::ZERO,
        Arc::new(AtomicUsize::new(0)),
    )
    .await;
    let socks = spawn_mock_socks5(None, Arc::new(AtomicUsize::new(0)), None, None).await;
    let clock = Arc::new(ManualClock::new(100_000));
    let engine = ProxyEngine::with_options(
        Config {
            listen_tcp: "127.0.0.1:0".to_owned(),
            proxy_url: format!("socks5h://{socks}"),
            dns_upstream: dns_srv.to_string(),
            allow_loopback_targets: true,
            ..Default::default()
        },
        EngineOptions {
            clock: Arc::clone(&clock) as Arc<dyn proxy_core::Clock>,
            ..Default::default()
        },
    )
    .unwrap();
    let exit = only_exit(&engine);
    engine.record_exit_failure(&exit, FailureKind::Timeout, "slow target");

    // EDNS padding bypasses the cache and singleflight path.
    let mut padded = build_dns_query(0x1114, &[("example.com.", DNS_TYPE_A)], false, true);
    padded.truncate(padded.len() - 2);
    padded.extend_from_slice(&[0, 5, 0, 12, 0, 1, 0]);
    engine.resolve_dns(&padded, None).await.unwrap();

    engine.record_exit_failure(&exit, FailureKind::Timeout, "slow target");
    for _ in 0..3 {
        assert!(exit.fsm.check_admissible(clock.now_ms()).is_ok());
    }
}
