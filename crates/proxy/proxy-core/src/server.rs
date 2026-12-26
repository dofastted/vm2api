use crate::client_host::{AMBIGUOUS_PEEK_TIMEOUT, peek_client_host, validate_forward_host};
use crate::config::{format_host_port, unmap_ip};
use crate::dialer::TunnelStream;
use crate::dns::{DomainRewrite, build_servfail, truncate_dns_udp, udp_max_payload_size};
use crate::error::ProxyError;
use crate::explicit::{ExplicitAck, handle_explicit_http_connect, handle_explicit_socks5};
use crate::oauth_block::{OAUTH_BLOCK_BANNER, is_oauth_block_dest, sniff_oauth_block};
use crate::relay::relay_tcp_bidirectional;
use crate::router::{
    HalfOpenGuard, ProxyEngine, ResolvedTarget, RoutingSnapshot, failure_kind_from_error,
};
use crate::socket_opts::{apply_tcp_keepalive, original_dst};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::watch;
use tracing::{debug, info, warn};

const DNS_MAX_UDP_SIZE: usize = 65_535;
const DNS_TCP_IDLE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
pub struct BoundAddrs {
    pub tcp: Option<SocketAddr>,
    pub dns_udp: Option<SocketAddr>,
    pub dns_tcp: Option<SocketAddr>,
    pub explicit_socks: Option<SocketAddr>,
    pub explicit_http: Option<SocketAddr>,
}

/// Running data-plane listeners with graceful shutdown and RAII connection drain.
pub struct RunningDataPlane {
    pub addrs: BoundAddrs,
    shutdown_tx: watch::Sender<bool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    engine: Arc<ProxyEngine>,
}

impl RunningDataPlane {
    pub fn shutdown_signal(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    /// Stop accepting new connections and wait up to `drain_timeout` for inflight
    /// connections (tracked via RAII `InflightGuard`) to finish cleanly.
    /// Returns remaining active count (`0` means fully drained).
    pub async fn shutdown_and_drain(self, drain_timeout: Duration) -> usize {
        let _ = self.shutdown_tx.send(true);
        for task in self.tasks {
            let _ = task.await;
        }
        self.engine.inflight.drain(drain_timeout).await
    }
}

/// Bind all configured data-plane listeners (`listen_tcp`, `listen_dns` UDP+TCP,
/// optional `listen_socks`, optional `listen_http`) and start accept loops.
pub async fn start_data_plane(engine: Arc<ProxyEngine>) -> Result<RunningDataPlane, ProxyError> {
    let snap = engine.snapshot_arc();
    let cfg = &snap.cfg;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut tasks = Vec::new();
    let mut addrs = BoundAddrs {
        tcp: None,
        dns_udp: None,
        dns_tcp: None,
        explicit_socks: None,
        explicit_http: None,
    };

    if !cfg.listen_tcp.trim().is_empty() {
        let ln = TcpListener::bind(cfg.listen_tcp.trim())
            .await
            .map_err(|e| {
                ProxyError::InvalidConfig(format!("listen tcp {}: {e}", cfg.listen_tcp))
            })?;
        let local = ln.local_addr()?;
        addrs.tcp = Some(local);
        let eng = Arc::clone(&engine);
        let mut rx = shutdown_rx.clone();
        tasks.push(tokio::spawn(async move {
            loop {
                tokio::select! {
                    accept = ln.accept() => {
                        match accept {
                            Ok((stream, peer)) => {
                                let e = Arc::clone(&eng);
                                tokio::spawn(async move {
                                    let _guard = e.inflight.enter();
                                    handle_transparent_tcp(e, stream, peer).await;
                                });
                            }
                            Err(e) => {
                                if *rx.borrow() { break; }
                                warn!(error = %e, "transparent tcp accept error");
                                tokio::time::sleep(Duration::from_millis(20)).await;
                            }
                        }
                    }
                    _ = rx.changed() => {
                        if *rx.borrow() { break; }
                    }
                }
            }
        }));
    }

    if !cfg.listen_dns.trim().is_empty() {
        let (udp_raw, dns_tcp_ln) = bind_dns_udp_and_tcp(cfg.listen_dns.trim()).await?;
        let udp = Arc::new(udp_raw);
        addrs.dns_udp = Some(udp.local_addr()?);
        addrs.dns_tcp = Some(dns_tcp_ln.local_addr()?);

        // UDP DNS loop
        {
            let eng = Arc::clone(&engine);
            let sock = Arc::clone(&udp);
            let mut rx = shutdown_rx.clone();
            tasks.push(tokio::spawn(async move {
                let mut buf = vec![0u8; DNS_MAX_UDP_SIZE];
                loop {
                    tokio::select! {
                        recv = sock.recv_from(&mut buf) => {
                            let (n, peer) = match recv {
                                Ok(v) => v,
                                Err(e) => {
                                    if *rx.borrow() { break; }
                                    warn!(error = %e, "dns udp recv error");
                                    continue;
                                }
                            };
                            let query = buf[..n].to_vec();
                            match eng.dns_inflight_sem.clone().try_acquire_owned() {
                                Ok(permit) => {
                                    let e = Arc::clone(&eng);
                                    let s = Arc::clone(&sock);
                                    tokio::spawn(async move {
                                        let _permit = permit;
                                        let _guard = e.inflight.enter();
                                        let reply = match e.resolve_dns(&query, Some(peer.ip())).await {
                                            Ok(r) => r,
                                            Err(err) => {
                                                warn!(peer = %peer, error = %err, "kin-egress dns udp resolve failed");
                                                e.metrics.dns_servfail.fetch_add(1, Ordering::Relaxed);
                                                match build_servfail(&query) {
                                                    Some(sf) => sf,
                                                    None => return,
                                                }
                                            }
                                        };
                                        let max_udp = udp_max_payload_size(&query);
                                        let reply = truncate_dns_udp(reply, max_udp);
                                        let _ = s.send_to(&reply, peer).await;
                                    });
                                }
                                Err(_) => {
                                    eng.metrics.dns_inflight_rejected.fetch_add(1, Ordering::Relaxed);
                                    eng.metrics.dns_servfail.fetch_add(1, Ordering::Relaxed);
                                    if let Some(sf) = build_servfail(&query) {
                                        let _ = sock.send_to(&sf, peer).await;
                                    }
                                }
                            }
                        }
                        _ = rx.changed() => {
                            if *rx.borrow() { break; }
                        }
                    }
                }
            }));
        }

        // TCP DNS loop (supports pipelined/reused queries per connection, exact Go parity)
        {
            let eng = Arc::clone(&engine);
            let mut rx = shutdown_rx.clone();
            tasks.push(tokio::spawn(async move {
                loop {
                    tokio::select! {
                        accept = dns_tcp_ln.accept() => {
                            match accept {
                                Ok((conn, peer)) => {
                                    let e = Arc::clone(&eng);
                                    let srx = rx.clone();
                                    tokio::spawn(async move {
                                        let _guard = e.inflight.enter();
                                        handle_dns_tcp_conn(e, conn, peer, srx).await;
                                    });
                                }
                                Err(e) => {
                                    if *rx.borrow() { break; }
                                    warn!(error = %e, "dns tcp accept error");
                                }
                            }
                        }
                        _ = rx.changed() => {
                            if *rx.borrow() { break; }
                        }
                    }
                }
            }));
        }
    }

    if !cfg.listen_socks.trim().is_empty() {
        let ln = TcpListener::bind(cfg.listen_socks.trim())
            .await
            .map_err(|e| {
                ProxyError::InvalidConfig(format!("listen socks {}: {e}", cfg.listen_socks))
            })?;
        addrs.explicit_socks = Some(ln.local_addr()?);
        let eng = Arc::clone(&engine);
        let mut rx = shutdown_rx.clone();
        tasks.push(tokio::spawn(async move {
            loop {
                tokio::select! {
                    accept = ln.accept() => {
                        match accept {
                            Ok((stream, peer)) => {
                                let e = Arc::clone(&eng);
                                tokio::spawn(async move {
                                    let _guard = e.inflight.enter();
                                    if let Err(err) = handle_explicit_socks5(e, stream).await {
                                        debug!(peer = %peer, class = err.class(), error = %err, "explicit socks5 ended");
                                    }
                                });
                            }
                            Err(e) => {
                                if *rx.borrow() { break; }
                                warn!(error = %e, "explicit socks5 accept error");
                            }
                        }
                    }
                    _ = rx.changed() => {
                        if *rx.borrow() { break; }
                    }
                }
            }
        }));
    }

    if !cfg.listen_http.trim().is_empty() {
        let ln = TcpListener::bind(cfg.listen_http.trim())
            .await
            .map_err(|e| {
                ProxyError::InvalidConfig(format!("listen http {}: {e}", cfg.listen_http))
            })?;
        addrs.explicit_http = Some(ln.local_addr()?);
        let eng = Arc::clone(&engine);
        let mut rx = shutdown_rx.clone();
        tasks.push(tokio::spawn(async move {
            loop {
                tokio::select! {
                    accept = ln.accept() => {
                        match accept {
                            Ok((stream, peer)) => {
                                let e = Arc::clone(&eng);
                                tokio::spawn(async move {
                                    let _guard = e.inflight.enter();
                                    if let Err(err) = handle_explicit_http_connect(e, stream).await {
                                        debug!(peer = %peer, class = err.class(), error = %err, "explicit http connect ended");
                                    }
                                });
                            }
                            Err(e) => {
                                if *rx.borrow() { break; }
                                warn!(error = %e, "explicit http accept error");
                            }
                        }
                    }
                    _ = rx.changed() => {
                        if *rx.borrow() { break; }
                    }
                }
            }
        }));
    }

    info!(
        proxy_id = %cfg.proxy_id,
        tcp = ?addrs.tcp,
        dns_udp = ?addrs.dns_udp,
        dns_tcp = ?addrs.dns_tcp,
        explicit_socks = ?addrs.explicit_socks,
        explicit_http = ?addrs.explicit_http,
        routes = snap.cfg.routes.len(),
        exits = snap.exits.len(),
        "kin-proxy data plane ready"
    );

    Ok(RunningDataPlane {
        addrs,
        shutdown_tx,
        tasks,
        engine,
    })
}

async fn bind_dns_udp_and_tcp(dns_spec: &str) -> Result<(UdpSocket, TcpListener), ProxyError> {
    let ephemeral = dns_spec.ends_with(":0");
    let attempts = if ephemeral { 16 } else { 1 };
    for attempt in 0..attempts {
        let udp = UdpSocket::bind(dns_spec)
            .await
            .map_err(|e| ProxyError::InvalidConfig(format!("listen dns udp {dns_spec}: {e}")))?;
        let udp_local = udp.local_addr()?;
        let tcp_spec = if ephemeral {
            udp_local.to_string()
        } else {
            dns_spec.to_owned()
        };
        match TcpListener::bind(&tcp_spec).await {
            Ok(tcp) => return Ok((udp, tcp)),
            Err(e)
                if ephemeral
                    && e.kind() == std::io::ErrorKind::AddrInUse
                    && attempt + 1 < attempts =>
            {
                continue;
            }
            Err(e) => {
                return Err(ProxyError::InvalidConfig(format!(
                    "listen dns tcp {tcp_spec}: {e}"
                )));
            }
        }
    }
    Err(ProxyError::InvalidConfig(format!(
        "listen dns {dns_spec}: could not find shared ephemeral UDP/TCP port"
    )))
}

async fn handle_transparent_tcp(engine: Arc<ProxyEngine>, stream: TcpStream, peer: SocketAddr) {
    apply_tcp_keepalive(&stream);
    let dest = match original_dst(&stream) {
        Ok(addr) => addr.to_string(),
        Err(ProxyError::SelfDestined { dest }) => {
            engine
                .metrics
                .tcp_self_destined_rejected
                .fetch_add(1, Ordering::Relaxed);
            warn!(peer = %peer, dest = %dest, "refusing self-destined transparent connection");
            return;
        }
        Err(e) => {
            warn!(peer = %peer, error = %e, "kin-egress failed to query original destination");
            return;
        }
    };
    if let Err(e) = forward_tcp_direct(&engine, stream, peer.ip(), &dest).await {
        if matches!(e, ProxyError::IdleClose { .. }) {
            debug!(peer = %peer, dest = %dest, class = e.class(), error = %e, "transparent forward ended");
        } else {
            warn!(peer = %peer, dest = %dest, class = e.class(), error = %e, "kin-egress transparent forward failed");
        }
    }
}

/// Forward a TCP client stream targeting `dest` on behalf of `src_ip`.
/// Exposed for both transparent accept loop and loopback integration tests without iptables.
pub async fn forward_tcp_direct(
    engine: &Arc<ProxyEngine>,
    stream: TcpStream,
    src_ip: IpAddr,
    dest: &str,
) -> Result<(), ProxyError> {
    apply_tcp_keepalive(&stream);
    let snap = engine.snapshot_arc();
    let src = unmap_ip(src_ip);

    // 1. Sniff CRAG `KIN-BLOCK\n` on TCP/443 BEFORE resolving/dialing upstream.
    let mut client = stream;
    let prefix =
        match sniff_oauth_block(&mut client, dest, snap.cfg.oauth_block_sniff_timeout()).await {
            Ok(p) => p,
            Err(e @ ProxyError::OAuthTokenBlocked { .. }) => {
                engine
                    .metrics
                    .tcp_oauth_blocked
                    .fetch_add(1, Ordering::Relaxed);
                return Err(e);
            }
            Err(e) => return Err(e),
        };

    // 2. Fail-closed route lookup by unmapped source IP.
    let resolved = match snap.route_for_ip(src) {
        Ok(r) => r,
        Err(e) => {
            engine.metrics.tcp_no_route.fetch_add(1, Ordering::Relaxed);
            return Err(e);
        }
    };

    forward_resolved_target(
        engine,
        &snap,
        resolved,
        TunnelStream::new(client, prefix),
        dest,
        true,
        None,
    )
    .await
}

pub async fn forward_resolved_target(
    engine: &Arc<ProxyEngine>,
    snap: &RoutingSnapshot,
    resolved: ResolvedTarget,
    mut client: TunnelStream,
    dest: &str,
    already_sniffed_oauth: bool,
    explicit_ack: Option<ExplicitAck>,
) -> Result<(), ProxyError> {
    engine.metrics.tcp_accepted.fetch_add(1, Ordering::Relaxed);

    let mut oauth_sniffed = already_sniffed_oauth;
    // For explicit proxies where a client pipelines early bytes immediately after
    // `CONNECT ...\r\n\r\n` (full `KIN-BLOCK\n` OR a fragmented proper prefix like `"KIN-"`),
    // finish sniffing BEFORE dialing upstream so marked connections never dial out.
    if !oauth_sniffed && is_oauth_block_dest(dest) && !client.read_prefix().is_empty() {
        let p = client.read_prefix();
        if p.starts_with(OAUTH_BLOCK_BANNER) {
            engine
                .metrics
                .tcp_oauth_blocked
                .fetch_add(1, Ordering::Relaxed);
            let err = ProxyError::OAuthTokenBlocked {
                dest: dest.to_owned(),
            };
            if let Some(ack) = explicit_ack {
                ack.send_err(&mut client, &err).await;
            }
            return Err(err);
        }
        if OAUTH_BLOCK_BANNER.starts_with(p) {
            match sniff_oauth_block(&mut client, dest, snap.cfg.oauth_block_sniff_timeout()).await {
                Ok(replayed) => {
                    client.prepend_prefix(replayed);
                    oauth_sniffed = true;
                }
                Err(err @ ProxyError::OAuthTokenBlocked { .. }) => {
                    engine
                        .metrics
                        .tcp_oauth_blocked
                        .fetch_add(1, Ordering::Relaxed);
                    if let Some(ack) = explicit_ack {
                        ack.send_err(&mut client, &err).await;
                    }
                    return Err(err);
                }
                Err(err) => return Err(err),
            }
        } else {
            // Non-matching first bytes already buffered; cannot be `KIN-BLOCK\n`.
            oauth_sniffed = true;
        }
    }

    let now_ms = engine.clock.now_ms();

    // Fail-closed exit admission: policy_blocked / manually_disabled / quarantined / cooldown / half_open_busy.
    if resolved.route_policy_blocked {
        engine
            .metrics
            .tcp_exit_unavailable
            .fetch_add(1, Ordering::Relaxed);
        let err = ProxyError::ExitUnavailable {
            exit_id: resolved.exit.exit_id.to_string(),
            reason: "policy_blocked".to_owned(),
        };
        if let Some(ack) = explicit_ack {
            ack.send_err(&mut client, &err).await;
        }
        return Err(err);
    }
    let round = resolved.exit.fsm.round();
    let admission = match resolved.exit.fsm.check_admissible(now_ms) {
        Ok(p) => p,
        Err(reason) => {
            engine
                .metrics
                .tcp_exit_unavailable
                .fetch_add(1, Ordering::Relaxed);
            let err = ProxyError::ExitUnavailable {
                exit_id: resolved.exit.exit_id.to_string(),
                reason: reason.to_owned(),
            };
            if let Some(ack) = explicit_ack {
                ack.send_err(&mut client, &err).await;
            }
            return Err(err);
        }
    };
    let mut half_open_guard = HalfOpenGuard::new(&resolved.exit, admission.acquired_half_open);

    // Per-route (falling back to top-level) `domain_forward` rewrite:
    // - Unique DNS mapping rewrites directly on the fast path.
    // - Ambiguous shared IP peeks initial client TLS SNI / HTTP Host (without consuming bytes)
    //   and forwards the matched observed hostname, falling back cleanly to the literal IP
    //   instead of failing closed with TCP RST.
    let dial_dest = if resolved.domain_forward {
        match resolved.exit.domain_table.resolve(dest, now_ms) {
            DomainRewrite::Literal(d) => d,
            DomainRewrite::Unique(rewritten) => rewritten,
            DomainRewrite::Ambiguous {
                dest: lit,
                port,
                candidates,
                ..
            } => {
                let (probed, fallback_reason) =
                    peek_client_host(&mut client, AMBIGUOUS_PEEK_TIMEOUT, explicit_ack.is_none())
                        .await;
                match probed {
                    Some((raw_host, source)) => match validate_forward_host(&raw_host) {
                        Some(norm_host)
                            if candidates.iter().any(|c| c.as_str() == norm_host.as_str()) =>
                        {
                            let rewritten = format_host_port(&norm_host, port);
                            engine
                                .metrics
                                .tcp_ambiguous_domain_sni_recovered
                                .fetch_add(1, Ordering::Relaxed);
                            info!(
                                exit_id = %resolved.exit.exit_id,
                                dest = %lit,
                                dial = %rewritten,
                                source = source,
                                "kin-egress domain_forward ambiguous_recovered"
                            );
                            rewritten
                        }
                        Some(norm_host) => {
                            engine
                                .metrics
                                .tcp_ambiguous_domain_literal_fallback
                                .fetch_add(1, Ordering::Relaxed);
                            warn!(
                                exit_id = %resolved.exit.exit_id,
                                dest = %lit,
                                host = %norm_host,
                                source = source,
                                reason = "host_not_observed",
                                "kin-egress domain_forward ambiguous_literal_fallback"
                            );
                            lit
                        }
                        None => {
                            engine
                                .metrics
                                .tcp_ambiguous_domain_literal_fallback
                                .fetch_add(1, Ordering::Relaxed);
                            warn!(
                                exit_id = %resolved.exit.exit_id,
                                dest = %lit,
                                source = source,
                                reason = "invalid_host",
                                "kin-egress domain_forward ambiguous_literal_fallback"
                            );
                            lit
                        }
                    },
                    None => {
                        let reason = if fallback_reason.is_empty() {
                            "no_sni_or_host"
                        } else {
                            fallback_reason
                        };
                        engine
                            .metrics
                            .tcp_ambiguous_domain_literal_fallback
                            .fetch_add(1, Ordering::Relaxed);
                        warn!(
                            exit_id = %resolved.exit.exit_id,
                            dest = %lit,
                            reason = reason,
                            "kin-egress domain_forward ambiguous_literal_fallback"
                        );
                        lit
                    }
                }
            }
        }
    } else {
        dest.to_owned()
    };

    // Global / per-exit / per-entity concurrency semaphore backpressure.
    let _permits = match engine.try_acquire_conn_permits(&resolved) {
        Ok(p) => p,
        Err(err) => {
            if let Some(ack) = explicit_ack {
                ack.send_err(&mut client, &err).await;
            }
            return Err(err);
        }
    };

    // Upstream dial (0-byte pre-connect max 1 retry; 407/SOCKS auth/post-write 0 retry).
    let upstream = match resolved
        .exit
        .dialer
        .dial(
            &dial_dest,
            Some(snap.cfg.dial_timeout()),
            Some(&engine.metrics),
        )
        .await
    {
        Ok(u) => {
            half_open_guard.disarm();
            engine.record_exit_success(&resolved.exit, false);
            u
        }
        Err(err) => {
            engine.metrics.tcp_failed.fetch_add(1, Ordering::Relaxed);
            warn!(
                exit_id = %resolved.exit.exit_id,
                dest = %dial_dest,
                class = err.class(),
                error = %err,
                "kin-egress upstream dial failed"
            );
            if let Some(kind) = failure_kind_from_error(&err) {
                half_open_guard.disarm();
                engine.record_admitted_failure(&resolved.exit, Some(round), kind, &err.to_string());
            }
            if let Some(ack) = explicit_ack {
                ack.send_err(&mut client, &err).await;
            }
            return Err(err);
        }
    };

    if let Some(ack) = explicit_ack {
        if let Err(err) = ack.send_ok(&mut client).await {
            engine.metrics.tcp_failed.fetch_add(1, Ordering::Relaxed);
            return Err(err);
        }
        // Per RFC 9110 / RFC 1928, standard non-pipelined explicit proxy clients do not
        // transmit inner tunnel bytes until after receiving `200` / SOCKS5 success ack.
        // Sniff directly over `TunnelStream` so both empty and fragmented prefixes are checked
        // before any inner bytes are relayed upstream.
        if !oauth_sniffed && is_oauth_block_dest(&dial_dest) {
            match sniff_oauth_block(
                &mut client,
                &dial_dest,
                snap.cfg.oauth_block_sniff_timeout(),
            )
            .await
            {
                Ok(replayed) => {
                    client.prepend_prefix(replayed);
                }
                Err(e @ ProxyError::OAuthTokenBlocked { .. }) => {
                    engine
                        .metrics
                        .tcp_oauth_blocked
                        .fetch_add(1, Ordering::Relaxed);
                    return Err(e);
                }
                Err(e) => return Err(e),
            }
        }
    }

    apply_tcp_keepalive(client.get_ref());
    apply_tcp_keepalive(upstream.get_ref());

    engine.metrics.tcp_active.fetch_add(1, Ordering::Relaxed);
    resolved.exit.active_conns.fetch_add(1, Ordering::Relaxed);
    resolved.exit.total_conns.fetch_add(1, Ordering::Relaxed);

    let res = relay_tcp_bidirectional(
        client,
        upstream,
        &dial_dest,
        &engine.buffer_pool,
        snap.cfg.idle_close(),
        &engine.clock,
    )
    .await;

    engine.metrics.tcp_active.fetch_sub(1, Ordering::Relaxed);
    resolved.exit.active_conns.fetch_sub(1, Ordering::Relaxed);

    match res {
        Ok(stats) => {
            engine.metrics.tcp_completed.fetch_add(1, Ordering::Relaxed);
            engine
                .metrics
                .bytes_tx
                .fetch_add(stats.client_to_upstream, Ordering::Relaxed);
            engine
                .metrics
                .bytes_rx
                .fetch_add(stats.upstream_to_client, Ordering::Relaxed);
            resolved
                .exit
                .bytes_tx
                .fetch_add(stats.client_to_upstream, Ordering::Relaxed);
            resolved
                .exit
                .bytes_rx
                .fetch_add(stats.upstream_to_client, Ordering::Relaxed);
            Ok(())
        }
        Err(err @ ProxyError::IdleClose { .. }) => {
            engine
                .metrics
                .tcp_idle_closed
                .fetch_add(1, Ordering::Relaxed);
            Err(err)
        }
        Err(err) => {
            engine.metrics.tcp_failed.fetch_add(1, Ordering::Relaxed);
            Err(err)
        }
    }
}

async fn handle_dns_tcp_conn(
    engine: Arc<ProxyEngine>,
    mut conn: TcpStream,
    peer: SocketAddr,
    shutdown: watch::Receiver<bool>,
) {
    while !*shutdown.borrow() {
        let mut hdr = [0u8; 2];
        let read_hdr = tokio::time::timeout(DNS_TCP_IDLE_TIMEOUT, conn.read_exact(&mut hdr)).await;
        if !matches!(read_hdr, Ok(Ok(_))) {
            return;
        }
        let size = usize::from(u16::from_be_bytes(hdr));
        if size == 0 || size > DNS_MAX_UDP_SIZE {
            return;
        }
        let mut query = vec![0u8; size];
        let read_body =
            tokio::time::timeout(DNS_TCP_IDLE_TIMEOUT, conn.read_exact(&mut query)).await;
        if !matches!(read_body, Ok(Ok(_))) {
            return;
        }

        // Clear client deadline while upstream attempt runs with its own timeout.
        let reply = match engine.dns_inflight_sem.clone().try_acquire_owned() {
            Ok(_permit) => match engine.resolve_dns(&query, Some(peer.ip())).await {
                Ok(r) => r,
                Err(e) => {
                    warn!(peer = %peer, error = %e, "kin-egress dns tcp resolve failed");
                    engine.metrics.dns_servfail.fetch_add(1, Ordering::Relaxed);
                    match build_servfail(&query) {
                        Some(sf) => sf,
                        None => return,
                    }
                }
            },
            Err(_) => {
                engine
                    .metrics
                    .dns_inflight_rejected
                    .fetch_add(1, Ordering::Relaxed);
                engine.metrics.dns_servfail.fetch_add(1, Ordering::Relaxed);
                match build_servfail(&query) {
                    Some(sf) => sf,
                    None => return,
                }
            }
        };

        if reply.is_empty() || reply.len() > DNS_MAX_UDP_SIZE {
            return;
        }
        let mut frame = Vec::with_capacity(2 + reply.len());
        frame.extend_from_slice(&(reply.len() as u16).to_be_bytes());
        frame.extend_from_slice(&reply);
        if !matches!(
            tokio::time::timeout(DNS_TCP_IDLE_TIMEOUT, conn.write_all(&frame)).await,
            Ok(Ok(()))
        ) {
            return;
        }
    }
}
