use proxy_core::capabilities_json;
use proxy_daemon::cli::{CliAction, DaemonArgs, usage_text, version_text};
use proxy_daemon::log_file::RotatingLogWriter;
use proxy_daemon::start_daemon;
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info, warn};

fn init_logging(args: &DaemonArgs) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));

    let (cfg_log_file, cfg_max_bytes, cfg_max_backups) = match args.load_config() {
        Ok(cfg) => (cfg.log_file, cfg.log_max_bytes, cfg.log_max_backups),
        Err(_) => (None, None, None),
    };
    let log_path = cfg_log_file
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::env::var("KIN_EGRESS_LOG_FILE")
                .ok()
                .or_else(|| std::env::var("KIN_PROXY_LOG_FILE").ok())
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        });

    if let Some(path) = log_path {
        match RotatingLogWriter::open(&path, cfg_max_bytes, cfg_max_backups) {
            Ok(writer) => {
                tracing_subscriber::fmt()
                    .with_env_filter(filter)
                    .with_ansi(false)
                    .with_writer(writer)
                    .with_target(false)
                    .init();
                return;
            }
            Err(err) => {
                tracing_subscriber::fmt()
                    .with_env_filter(filter)
                    .with_writer(std::io::stderr)
                    .with_target(false)
                    .init();
                warn!(
                    path = %path,
                    error = %err,
                    "kin-proxy failed to open log_file; falling back to stderr"
                );
                return;
            }
        }
    }

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();
}

#[tokio::main]
async fn main() {
    // A separate mode with its own `-config`: dispatch before the proxy's parser and logging.
    #[cfg(unix)]
    if std::env::args_os().nth(1).is_some_and(|a| a == "slot-gate") {
        let rest: Vec<String> = std::env::args().skip(2).collect();
        std::process::exit(proxy_daemon::slot_gate::run(&rest).await);
    }

    let args = match DaemonArgs::parse_from_env_args() {
        Ok(CliAction::PrintVersion) => {
            println!("{}", version_text());
            return;
        }
        Ok(CliAction::PrintCapabilities) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&capabilities_json())
                    .unwrap_or_else(|_| "{}".to_owned())
            );
            return;
        }
        Ok(CliAction::PrintHelp) => {
            println!("{}", usage_text());
            return;
        }
        Ok(CliAction::Run(a)) => *a,
        Err(msg) => {
            eprintln!("kin-proxy: {msg}\n{}", usage_text());
            std::process::exit(2);
        }
    };

    init_logging(&args);

    let drain_timeout = Duration::from_millis(args.drain_timeout_ms);
    let sighup_args = Arc::new(args.clone());

    // Register SIGHUP synchronously BEFORE `start_daemon` (TLS root init / socket bind)
    // so a reload signal arriving immediately after spawn never kills the process via SIG_DFL.
    #[cfg(unix)]
    let sighup_sig = if sighup_args.config_path.is_some() {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok()
    } else {
        None
    };

    let running = match start_daemon(args).await {
        Ok(r) => r,
        Err(err) => {
            error!(error = %err, "kin-proxy startup failed");
            std::process::exit(1);
        }
    };

    #[cfg(unix)]
    let sighup_handle = sighup_sig.map(|mut sig| {
        let engine = Arc::clone(&running.engine);
        let reload_args = Arc::clone(&sighup_args);
        let mut shutdown = running.data_plane.shutdown_signal();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    maybe = sig.recv() => {
                        if maybe.is_none() {
                            break;
                        }
                        match reload_args.load_config().and_then(|cfg| {
                            engine.apply_full_config(cfg).map_err(|e| e.to_string())
                        }) {
                            Ok(receipt) => {
                                info!(
                                    epoch = receipt.epoch,
                                    rev = receipt.rev,
                                    routes = receipt.routes,
                                    exits = receipt.exits,
                                    preserved_exits = receipt.preserved_exits,
                                    "kin-proxy SIGHUP reload applied"
                                );
                            }
                            Err(err) => {
                                warn!(error = %err, "kin-proxy reload rejected, keeping current config");
                            }
                        }
                    }
                    res = shutdown.changed() => {
                        if res.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
        })
    });

    wait_for_shutdown_signal().await;
    info!(
        drain_timeout_ms = drain_timeout.as_millis() as u64,
        "shutdown signal received, draining kin-proxy"
    );

    if let Some(ctrl) = running.control {
        let _ = ctrl.shutdown_tx.send(());
        match ctrl.join_handle.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!(error = %e, "control server exited with error"),
            Err(e) => warn!(error = %e, "control server task panicked"),
        }
    }

    let remaining = running.data_plane.shutdown_and_drain(drain_timeout).await;
    let _ = running.prober.await;

    #[cfg(unix)]
    if let Some(h) = sighup_handle {
        h.abort();
    }

    if remaining > 0 {
        warn!(
            remaining,
            "kin-proxy drain timeout reached with active connections"
        );
    } else {
        info!("kin-proxy stopped cleanly");
    }
}

async fn wait_for_shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
