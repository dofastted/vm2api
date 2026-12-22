#[cfg(unix)]
use gateway_bin::start_embedded_scheduler_uds_with_all_services;
use gateway_bin::{
    ControlPlaneRuntime, DataplaneMode, GatewayConfig, GatewayHttpState, GatewayRateLimiter,
    GatewayRole, GatewayRuntimeMeta, GatewayStatsCollector, HandoverCoordinator, MUST_FINISH_WAIT,
    NodeSupervisor, RouteOwnership, SpecReloadCoordinator, WiredGatewayRuntime,
    build_gateway_router, cluster_ready, events,
};
use gateway_proto::{SpecRegistry, global_spec_registry};
use scheduler_core::SchedulerEngine;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
#[cfg(unix)]
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::oneshot;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

fn active_vm_id(project_root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(project_root.join("vms").join("active.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    v.get("active_vm")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if let Some(code) = gateway_bin::cli_ops::maybe_run_from_args() {
        std::process::exit(code);
    }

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
        .thread_stack_size(8 * 1024 * 1024)
        .thread_name("kin-gw-worker")
        .build()?;

    runtime.block_on(run_gateway(cfg, route_ownership))
}

/// `applyPgMigrations` on boot for both roles, like Node's `openDatabaseAsync`: a leader and a
/// blue-green standby (or a Node process) serialise on the same `pg_try_advisory_lock` key, so the
/// one that gets it second finds nothing pending; a standby promoted later never runs on a schema
/// missing its migrations. Checksum / registry failures refuse to start.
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
    let applied = vm2_store::migrations::apply_migrations(&store_cfg, &opts).await?;
    info!(
        standby = cfg.standby_start,
        applied = applied.len(),
        files = ?applied,
        "pg schema migrations up to date"
    );
    Ok(())
}

// A hosted Node child only starts *after* the embedded scheduler reads its state.
// Use the shared migration ledger and advisory lock before opening the store; Node
// then sees an up-to-date schema. Leave external Node and pure proxy mode alone.
async fn prepare_gateway_schema(
    cfg: &GatewayConfig,
    ownership: &RouteOwnership,
) -> Result<(), Box<dyn std::error::Error>> {
    let hosted_dataplane = cfg.manage_node && cfg.dataplane_mode != DataplaneMode::Off;
    if !ownership.needs_node() || ownership.any_control_plane_rust() || hosted_dataplane {
        run_schema_migrations(cfg).await?;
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
    #[cfg(unix)]
    if !cfg.standby_start && cfg.bluegreen_enabled && cfg.bootstrap_lock_fd.is_none() {
        match handover.try_acquire_leader_lock() {
            Ok(true) => {}
            Ok(false) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "vm2api_control_plane_already_running: stop the other controller first",
                )
                .into());
            }
            Err(e) => return Err(e.into()),
        }
    }

    prepare_gateway_schema(&cfg, &route_ownership).await?;

    // 1. Wire concrete `gateway-{store,risk,proto,upstream}` runtime and background supervisors.
    let mut wired = match WiredGatewayRuntime::open_with_handover(
        &cfg,
        Arc::clone(&engine),
        Some(Arc::clone(&handover)),
        route_ownership.any_rust_mounted(),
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

    // Activation can arrive as soon as standby reports readiness. Buffer only SIGUSR2:
    // a delayed SIGUSR1 could demote the leader after rollback, and shutdown must stay immediate.
    #[cfg(unix)]
    let mut sigusr2 = signal(SignalKind::user_defined2())?;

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
                ControlPlaneRuntime::start(
                    &cfg,
                    Arc::clone(&engine),
                    w,
                    Arc::clone(&handover),
                    Arc::clone(&route_ownership),
                    Arc::clone(&restoring_flag),
                )
                .await,
            )
        } else {
            warn!("control-plane route group assigned to rust but gateway-store is unavailable");
            None
        }
    } else {
        None
    };

    let runtime_meta = GatewayRuntimeMeta::from_config(&cfg);
    let public_base_url = runtime_meta.base_url.clone();

    // 4a. Bounded cluster SSH readiness wait (`KIN_CLUSTER_READY_WAIT_MS`) before binding the
    //     public port (leader only; standby never delays its port).
    if !cfg.standby_start {
        let wait_ms = cluster_ready::cluster_ready_wait_ms_from_process();
        if wait_ms > 0 {
            if let Some(cp) = control_plane.as_ref() {
                let t0 = Instant::now();
                let links = cp.wait_cluster_ready(Duration::from_millis(wait_ms)).await;
                let elapsed = t0.elapsed().as_millis() as u64;
                events::emit(&cluster_ready::line(elapsed, wait_ms, links));
            }
        }
    }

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
    .with_runtime_meta(runtime_meta)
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

    let caps = events::capabilities();
    let active_vm = active_vm_id(&cfg.project_root);
    let cache_mode = if cfg.redis_url.is_some() {
        "redis"
    } else {
        "l1"
    };
    events::emit(&events::vm2api_started(&events::Started {
        port: cfg.listen_port,
        base_url: public_base_url.as_deref(),
        db_engine: "postgres",
        cache_mode,
        active_vm: active_vm.as_deref(),
        features: &events::FEATURES,
        capabilities: &caps,
        rewrite: false,
        standby: cfg.standby_start,
    }));
    if cfg.standby_start && !spawn_node {
        let cp_warm = control_plane.clone();
        tokio::spawn(async move {
            let t0 = Instant::now();
            let links = match cp_warm {
                Some(cp) => cp.wait_cluster_ready(Duration::from_secs(30)).await,
                None => serde_json::json!({ "ready": 0, "total": 0 }),
            };
            let elapsed = t0.elapsed().as_millis() as u64;
            events::emit(&events::standby_warm(elapsed, links));
        });
    }

    let (http_shutdown_tx, http_shutdown_rx) = oneshot::channel::<()>();
    let server_handle = tokio::spawn(async move {
        if let Err(e) = axum::serve(
            gateway_bin::image_transport::GatewayListener(listener),
            router.into_make_service_with_connect_info::<gateway_bin::image_transport::GatewayConnection>(),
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
        let mut sigusr1 = signal(SignalKind::user_defined1())?;
        let mut sighup = signal(SignalKind::hangup())?;
        let mut sigterm = signal(SignalKind::terminate())?;
        let mut sigint = signal(SignalKind::interrupt())?;

        loop {
            tokio::select! {
                _ = sigusr1.recv() => {
                    if handover.can_accept_sigusr1() {
                        if let Some(cp) = control_plane.as_ref() {
                            let _ = cp.stop_leader_jobs_for_handover();
                        }
                        if let Some(w) = wired.as_mut() {
                            w.stop_background_jobs_graceful(Duration::from_secs(3)).await;
                        }
                    }
                    let cp_wait = control_plane.clone();
                    let cp_demote = control_plane.clone();
                    handover
                        .handle_sigusr1_bluegreen(
                            node_supervisor.as_ref(),
                            log_sink.as_ref(),
                            billing_auth.as_ref(),
                            Some(&engine),
                            scheduler_store.as_ref(),
                            observability.as_ref(),
                            async move {
                                match cp_wait {
                                    Some(cp) => cp.wait_must_finish_jobs(MUST_FINISH_WAIT).await,
                                    None => (true, Vec::new()),
                                }
                            },
                            async move {
                                if let Some(cp) = cp_demote {
                                    cp.finish_handover_demote().await;
                                }
                            },
                        )
                        .await;
                }
                _ = sigusr2.recv() => {
                    if handover.role() == GatewayRole::Standby {
                        if let Some(w) = wired.as_ref()
                            && let Err(reason) = w.sync_topology_now("sigusr2_pre_hydrate").await
                        {
                            events::emit_stderr(&events::standby_activate_failed(reason));
                            continue;
                        }
                    }
                    let handover_gone = Arc::clone(&handover);
                    let cp_gone = control_plane.clone();
                    let on_peer_gone: Option<Box<dyn FnOnce() + Send>> = Some(Box::new(move || {
                        tokio::spawn(async move {
                            let deferred = cp_gone
                                .as_ref()
                                .map(|cp| cp.deferred_keys())
                                .unwrap_or_default();
                            let cp_recycle = cp_gone.clone();
                            handover_gone
                                .run_exclusive_pass(
                                    deferred,
                                    async move {
                                        match cp_recycle {
                                            Some(cp) => cp.recycle_stale_codex_kernels().await,
                                            None => events::empty_codex_recycled(),
                                        }
                                    },
                                    async move {
                                        match cp_gone {
                                            Some(cp) => cp.mark_exclusive_pass().await,
                                            None => Vec::new(),
                                        }
                                    },
                                    None,
                                )
                                .await;
                        });
                    }));
                    let cp_promote = control_plane.clone();
                    let tasks: Vec<String> = if control_plane.is_some() {
                        vec!["cluster".to_owned(), "control-plane".to_owned()]
                    } else {
                        Vec::new()
                    };
                    let promoted = handover
                        .handle_sigusr2_bluegreen(
                            node_supervisor.as_ref(),
                            Some(&engine),
                            scheduler_store.as_ref(),
                            &tasks,
                            on_peer_gone,
                            async move {
                                if let Some(cp) = cp_promote {
                                    cp.promote_to_leader().await
                                } else {
                                    Ok(())
                                }
                            },
                        )
                        .await;
                    if promoted {
                        if let Some(w) = wired.as_ref() {
                            w.notify_topology_resync();
                        }
                    }
                }
                _ = sighup.recv() => {
                    let deferred = control_plane
                        .as_ref()
                        .map(|cp| cp.deferred_keys())
                        .unwrap_or_default();
                    let cp_recycle = control_plane.clone();
                    let cp_excl = control_plane.clone();
                    handover
                        .handle_sighup_bluegreen(
                            node_supervisor.as_ref(),
                            deferred,
                            async move {
                                match cp_recycle {
                                    Some(cp) => cp.recycle_stale_codex_kernels().await,
                                    None => events::empty_codex_recycled(),
                                }
                            },
                            async move {
                                match cp_excl {
                                    Some(cp) => cp.mark_exclusive_pass().await,
                                    None => Vec::new(),
                                }
                            },
                        )
                        .await;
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

#[cfg(test)]
mod startup_tests {
    use super::*;

    #[tokio::test]
    async fn hosted_node_cannot_skip_a_failed_schema_check_before_hydration() {
        let ownership = RouteOwnership::embedded_default();
        let mut cfg = GatewayConfig {
            // Invalid locally: no DB, child process or network access required.
            database_url: Some("postgresql://[invalid".into()),
            manage_node: true,
            ..Default::default()
        };
        for mode in [DataplaneMode::Anthropic, DataplaneMode::All] {
            cfg.dataplane_mode = mode;
            for standby in [false, true] {
                cfg.standby_start = standby;
                assert!(prepare_gateway_schema(&cfg, &ownership).await.is_err());
            }
        }
        cfg.dataplane_mode = DataplaneMode::Off;
        prepare_gateway_schema(&cfg, &ownership).await.unwrap();
        cfg.dataplane_mode = DataplaneMode::All;
        cfg.manage_node = false;
        prepare_gateway_schema(&cfg, &ownership).await.unwrap();
    }
}
