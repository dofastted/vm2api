#[cfg(unix)]
use gateway_bin::start_embedded_scheduler_uds_with_all_services;
use gateway_bin::{
    ControlPlaneRuntime, DataplaneMode, GatewayConfig, GatewayHttpState, GatewayRateLimiter,
    GatewayRole, GatewayRuntimeMeta, GatewayStatsCollector, HandoverCoordinator, NodeSupervisor,
    RouteOwnership, SpecReloadCoordinator, WiredGatewayRuntime, build_gateway_router,
};
use gateway_proto::{SpecRegistry, global_spec_registry};
use scheduler_core::SchedulerEngine;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tokio::sync::oneshot;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let mut cfg = GatewayConfig::from_env()?;
    // Refuse to start on an owner request the code cannot honour (e.g. KIN_CONTROL_PLANE=rust while
    // control-plane routes are still Node-only), before any port is bound or child spawned.
    let route_ownership = Arc::new(RouteOwnership::from_env().map_err(std::io::Error::other)?);
    // Zero-Node invariant: without a hosted Node child nothing else can own the scheduler topology.
    // Must run before `WiredGatewayRuntime` opens (it reads `topology_owner`).
    if cfg.enforce_zero_node_topology(route_ownership.needs_node()) {
        warn!(
            "KIN_SCHEDULER_TOPOLOGY_OWNER=node ignored: no route needs the hosted Node child \
             (zero-Node mode), so the scheduler topology owner is forced to rust"
        );
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(cfg.worker_threads)
        .thread_name("kin-gw-worker")
        .build()?;

    runtime.block_on(run_gateway(cfg, route_ownership))
}

/// Leader: `apply_migrations` (refuses to start on failure, like Node's `applyPgMigrations`).
/// Standby: `verify_migrations` under the same `pg_try_advisory_lock` key (waits out a leader or
/// Node that is migrating, never writes); a checksum mismatch refuses to start, pending files warn.
async fn run_schema_migrations(cfg: &GatewayConfig) -> Result<(), Box<dyn std::error::Error>> {
    let store_cfg = cfg.to_store_config();
    if store_cfg
        .database_url
        .as_deref()
        .is_none_or(|u| u.trim().is_empty())
    {
        warn!("no PostgreSQL database_url configured; skipping schema migrations");
        return Ok(());
    }
    let opts = vm2_store::migrations::MigrateOptions::default();
    if cfg.standby_start {
        let report = vm2_store::migrations::verify_migrations(&store_cfg, &opts).await?;
        if report.pending.is_empty() {
            info!(
                verified = report.verified,
                non_canonical = report.non_canonical.len(),
                "standby verified pg schema migrations"
            );
        } else {
            warn!(
                verified = report.verified,
                pending = ?report.pending,
                "standby found pending pg schema migrations; the leader applies them"
            );
        }
    } else {
        let applied = vm2_store::migrations::apply_migrations(&store_cfg, &opts).await?;
        info!(
            applied = applied.len(),
            files = ?applied,
            "pg schema migrations up to date"
        );
    }
    Ok(())
}

async fn run_gateway(
    cfg: GatewayConfig,
    route_ownership: Arc<RouteOwnership>,
) -> Result<(), Box<dyn std::error::Error>> {
    let engine = Arc::new(SchedulerEngine::new(cfg.engine_options()));
    if cfg.standby_start {
        engine.set_role(scheduler_proto::Role::Standby);
    }
    let owned_node_types = cfg.dataplane_platforms.owned_node_types();
    if !owned_node_types.is_empty() {
        engine.set_dataplane_owned_node_types(&owned_node_types);
    }

    let initial_role = if cfg.standby_start {
        GatewayRole::Standby
    } else {
        GatewayRole::Leader
    };
    let handover = Arc::new(HandoverCoordinator::with_options(
        initial_role,
        cfg.bootstrap_lock_fd,
        cfg.data_dir.clone(),
        cfg.bluegreen_enabled,
        cfg.shutdown_drain_timeout_ms,
    ));

    // 0. PostgreSQL schema migrations when no Node control plane runs them first (Node's
    //    `database.mjs` applies them on boot). Before any store hydration, background job or
    //    Node child, so an empty database is fully migrated before anything reads it.
    if !route_ownership.needs_node() || route_ownership.any_control_plane_rust() {
        run_schema_migrations(&cfg).await?;
    }

    // 1. Wire concrete `gateway-{store,risk,proto,upstream}` runtime and background supervisors.
    let mut wired = match WiredGatewayRuntime::open_with_handover(
        &cfg,
        Arc::clone(&engine),
        Some(Arc::clone(&handover)),
    )
    .await
    {
        Ok(rt) => Some(rt),
        Err(e) if cfg.dataplane_mode == DataplaneMode::Off => {
            warn!(
                error = %e,
                "gateway-store unavailable in mode=off; continuing with pure reverse proxy"
            );
            None
        }
        Err(e) => return Err(e.into()),
    };

    let cache_sink = wired.as_ref().map(|w| Arc::clone(&w.cache_sink));
    let dataplane = wired.as_ref().map(|w| w.dataplane.clone());
    let log_sink = wired.as_ref().map(|w| Arc::clone(&w.dataplane.log_sink));
    let billing_auth = wired.as_ref().map(|w| Arc::clone(&w.store.auth));
    let scheduler_store = wired.as_ref().map(|w| Arc::clone(&w.store.scheduler_store));
    let observability = wired.as_ref().map(|w| Arc::clone(&w.store.observability));
    let bg_tasks = wired
        .as_ref()
        .map(|w| w.background_task_names())
        .unwrap_or_default();
    let (spec_registry, spec_reload) = match wired.as_ref() {
        Some(w) => (Arc::clone(&w.spec_registry), w.spec_reload.clone()),
        None => {
            let reg = Arc::new(SpecRegistry::new(cfg.project_root.clone()));
            global_spec_registry().store_loaded((*reg.current()).clone());
            let coord = SpecReloadCoordinator::new(Arc::clone(&reg), None, None);
            (reg, coord)
        }
    };

    let stats_collector = GatewayStatsCollector {
        engine: Arc::clone(&engine),
        handover: Arc::clone(&handover),
        store: wired.as_ref().map(|w| Arc::clone(&w.store)),
        dataplane_mode: cfg.dataplane_mode,
        worker_threads: cfg.worker_threads,
        background_tasks: Arc::new(bg_tasks.clone()),
    };

    let restoring_flag = Arc::new(AtomicBool::new(false));

    // 2. Start in-process `scheduler-daemon` UDS server before spawning hosted Node child.
    #[cfg(unix)]
    let scheduler_host = start_embedded_scheduler_uds_with_all_services(
        Arc::clone(&engine),
        cfg.scheduler_socket.clone(),
        Some(cfg.scheduler_token_file.clone()),
        Some(cfg.scheduler_cap_file.clone()),
        cfg.internal_token.clone(),
        cache_sink,
        Some(stats_collector.clone()),
        Some(spec_reload.clone()),
        Some(Arc::clone(&restoring_flag)),
        cfg.scheduler_reap_interval_ms,
    )
    .await
    .map_err(std::io::Error::other)?;

    // 3. Spawn hosted Node control-plane child on `127.0.0.1:<node_port>` (stripping FD=9)
    //    and propagating file-backed `CRAG_PROTOCOL_SPEC_PATH` when present.
    let spawn_node = cfg.manage_node && route_ownership.needs_node();
    let node_supervisor = if spawn_node {
        Some(NodeSupervisor::spawn_with_spec_registry(
            cfg.clone(),
            Some(Arc::clone(&spec_registry)),
        ))
    } else {
        None
    };

    // Relay Node's `standby-warm` event when booting in blue-green standby mode.
    if cfg.standby_start {
        if let Some(sup) = node_supervisor.as_ref() {
            let mut rx = sup.subscribe_events();
            tokio::spawn(async move {
                while let Ok(ev) = rx.recv().await {
                    if ev.name == "standby-warm" {
                        println!("{}", ev.raw);
                        break;
                    }
                }
            });
        }
    }

    // 3b. Mount in-process Rust control plane ONLY when at least one control-plane or `other`
    //     route group is assigned to `rust` (`KIN_CONTROL_PLANE` / `KIN_ROUTE_OWNER_*`).
    let control_plane = if route_ownership.any_rust_mounted() {
        if let Some(w) = wired.as_ref() {
            Some(
                ControlPlaneRuntime::start(&cfg, Arc::clone(&engine), w, Arc::clone(&handover))
                    .await,
            )
        } else {
            warn!("control-plane route group assigned to rust but gateway-store is unavailable");
            None
        }
    } else {
        None
    };

    // 4. Bind external `:8787` (`PORT`) HTTP/WS gateway listener.
    let node_addr = format!("{}:{}", cfg.node_host, cfg.node_port);
    let mut http_state = GatewayHttpState::new(
        Arc::clone(&handover),
        cfg.dataplane_mode,
        node_addr,
        dataplane,
    )
    .with_dataplane_platforms(cfg.dataplane_platforms)
    .with_rate_limiter(GatewayRateLimiter::new(
        cfg.rate_capacity,
        cfg.rate_refill_per_sec,
        cfg.rate_capacity_explicit,
    ))
    .with_max_body_bytes(cfg.max_body_bytes)
    .with_internal_stats(cfg.internal_token.clone(), stats_collector)
    .with_spec_reload(cfg.internal_token.clone(), spec_reload)
    .with_restoring(restoring_flag)
    .with_runtime_meta(GatewayRuntimeMeta::from_config(&cfg))
    .with_route_ownership(Arc::clone(&route_ownership));
    if let Some(cp) = control_plane.as_ref() {
        http_state = http_state.with_control_plane(Arc::clone(cp));
    }
    let router = build_gateway_router(http_state);

    let addr: SocketAddr = format!("{}:{}", cfg.listen_host, cfg.listen_port).parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!(
        listen = %addr,
        node_port = cfg.node_port,
        dataplane_mode = cfg.dataplane_mode.as_str(),
        topology_owner = cfg.topology_owner.as_str(),
        lease_ttl_ms = cfg.scheduler_lease_ttl_ms,
        config_barrier_timeout_ms = cfg.scheduler_config_barrier_timeout_ms,
        reap_interval_ms = cfg.scheduler_reap_interval_ms,
        role = ?initial_role,
        worker_threads = cfg.worker_threads,
        db_driver = ?cfg.db_driver,
        pg_pool_max = cfg.pg_pool_max,
        redis_configured = cfg.redis_url.is_some(),
        redis_state_separate = wired
            .as_ref()
            .is_some_and(|w| w.store.cache.has_separate_state_redis()),
        background_tasks = ?bg_tasks,
        "kin-gateway listening"
    );

    HandoverCoordinator::emit_event("vm2api-started", false);
    if cfg.standby_start && !spawn_node {
        HandoverCoordinator::emit_event("standby-warm", false);
    }

    let (http_shutdown_tx, http_shutdown_rx) = oneshot::channel::<()>();
    let server_handle = tokio::spawn(async move {
        if let Err(e) = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = http_shutdown_rx.await;
        })
        .await
        {
            warn!(error = %e, "kin-gateway HTTP server exited with error");
        }
    });

    // 5. PID 1 Blue-Green signal loop (`SIGUSR1`, `SIGUSR2`, `SIGHUP`, `SIGTERM`, `SIGINT`).
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigusr1 = signal(SignalKind::user_defined1())?;
        let mut sigusr2 = signal(SignalKind::user_defined2())?;
        let mut sighup = signal(SignalKind::hangup())?;
        let mut sigterm = signal(SignalKind::terminate())?;
        let mut sigint = signal(SignalKind::interrupt())?;

        loop {
            tokio::select! {
                _ = sigusr1.recv() => {
                    if handover.can_accept_sigusr1() {
                        if let Some(cp) = control_plane.as_ref() {
                            cp.begin_handover_demote(Duration::from_secs(3)).await;
                        }
                        if let Some(w) = wired.as_mut() {
                            w.stop_background_jobs_graceful(Duration::from_secs(3)).await;
                        }
                    }
                    handover
                        .handle_sigusr1_with_persistence(
                            node_supervisor.as_ref(),
                            log_sink.as_ref(),
                            billing_auth.as_ref(),
                            Some(&engine),
                            scheduler_store.as_ref(),
                            observability.as_ref(),
                        )
                        .await;
                }
                _ = sigusr2.recv() => {
                    if handover.role() == GatewayRole::Standby {
                        if let Some(w) = wired.as_ref() {
                            w.sync_topology_now("sigusr2_pre_hydrate").await;
                        }
                    }
                    let promoted = handover
                        .handle_sigusr2_with_persistence(
                            node_supervisor.as_ref(),
                            Some(&engine),
                            scheduler_store.as_ref(),
                        )
                        .await;
                    if promoted {
                        if let Some(cp) = control_plane.as_ref() {
                            cp.promote_to_leader().await;
                        }
                        if let Some(w) = wired.as_ref() {
                            w.notify_topology_resync();
                        }
                    }
                }
                _ = sighup.recv() => {
                    handover.handle_sighup(node_supervisor.as_ref()).await;
                }
                _ = sigterm.recv() => {
                    let _ = http_shutdown_tx.send(());
                    handover.set_shutting_down(true);
                    let drained = handover
                        .wait_inflight_drain(handover.shutdown_drain_timeout())
                        .await;
                    info!(
                        drained,
                        remaining = handover.in_flight_count(),
                        "gateway in-flight drain complete"
                    );
                    if let Some(cp) = control_plane.as_ref() {
                        cp.shutdown().await;
                    }
                    if let Some(w) = wired.as_mut() {
                        w.stop_background_jobs_graceful(Duration::from_secs(3)).await;
                    }
                    handover
                        .finalize_sigterm_with_persistence(
                            node_supervisor,
                            log_sink.as_ref(),
                            billing_auth.as_ref(),
                            Some(&engine),
                            scheduler_store.as_ref(),
                            observability.as_ref(),
                        )
                        .await;
                    break;
                }
                _ = sigint.recv() => {
                    let _ = http_shutdown_tx.send(());
                    handover.set_shutting_down(true);
                    let drained = handover
                        .wait_inflight_drain(handover.shutdown_drain_timeout())
                        .await;
                    info!(
                        drained,
                        remaining = handover.in_flight_count(),
                        "gateway in-flight drain complete"
                    );
                    if let Some(cp) = control_plane.as_ref() {
                        cp.shutdown().await;
                    }
                    if let Some(w) = wired.as_mut() {
                        w.stop_background_jobs_graceful(Duration::from_secs(3)).await;
                    }
                    handover
                        .finalize_sigterm_with_persistence(
                            node_supervisor,
                            log_sink.as_ref(),
                            billing_auth.as_ref(),
                            Some(&engine),
                            scheduler_store.as_ref(),
                            observability.as_ref(),
                        )
                        .await;
                    break;
                }
            }
        }
        scheduler_host.shutdown().await;
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        let _ = http_shutdown_tx.send(());
        handover.set_shutting_down(true);
        let _ = handover
            .wait_inflight_drain(handover.shutdown_drain_timeout())
            .await;
        if let Some(w) = wired.as_mut() {
            w.stop_background_jobs_graceful(Duration::from_secs(3))
                .await;
        }
        handover
            .finalize_sigterm_with_persistence(
                node_supervisor,
                log_sink.as_ref(),
                billing_auth.as_ref(),
                Some(&engine),
                scheduler_store.as_ref(),
                observability.as_ref(),
            )
            .await;
    }

    let _ = server_handle.await;
    Ok(())
}
