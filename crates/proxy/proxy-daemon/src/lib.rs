pub mod auth;
pub mod cli;
pub mod control;
pub mod log_file;
#[cfg(unix)]
pub mod slot_gate;

use crate::cli::DaemonArgs;
use crate::control::{RunningControlServer, start_control_server};
use proxy_core::{
    EngineOptions, ProxyEngine, RunningDataPlane, spawn_background_prober, start_data_plane,
};
use std::sync::Arc;
use tracing::{info, warn};

/// Initialize `ProxyEngine` from `--config` (applying CLI flag overrides), falling back
/// to `--snapshot-path` (`last_known_good`, `offline_renew_only`) when `--config` is absent
/// or fails to read while a valid snapshot exists.
pub fn init_engine(args: &DaemonArgs) -> Result<Arc<ProxyEngine>, String> {
    let opts = EngineOptions {
        snapshot_path: args.snapshot_path.clone(),
        ..EngineOptions::default()
    };

    if args.config_path.is_some() {
        match args.load_config() {
            Ok(cfg) => {
                if cfg.listen_tcp.trim().is_empty()
                    && cfg.listen_socks.trim().is_empty()
                    && cfg.listen_http.trim().is_empty()
                {
                    return Err("listen tcp address is required".to_owned());
                }
                let engine = ProxyEngine::with_options(cfg, opts).map_err(|e| e.to_string())?;
                if args.snapshot_path.is_some() {
                    if let Err(e) = engine.persist_current_snapshot() {
                        warn!(error = %e, "failed to write initial route snapshot");
                    }
                }
                return Ok(engine);
            }
            Err(cfg_err) => {
                if let Some(ref snap_path) = args.snapshot_path {
                    if snap_path.exists() {
                        warn!(
                            error = %cfg_err,
                            snapshot = %snap_path.display(),
                            "falling back to last_known_good route snapshot (offline_renew_only)"
                        );
                        return ProxyEngine::from_snapshot_file(snap_path, opts).map_err(|e| {
                            format!("config error ({cfg_err}); snapshot error ({e})")
                        });
                    }
                }
                return Err(cfg_err);
            }
        }
    }

    if let Some(ref snap_path) = args.snapshot_path {
        if snap_path.exists() && args.proxy_url.is_none() {
            info!(
                snapshot = %snap_path.display(),
                "booting kin-proxy from last_known_good snapshot"
            );
            return ProxyEngine::from_snapshot_file(snap_path, opts).map_err(|e| e.to_string());
        }
    }

    let cfg = args.load_config()?;
    if cfg.listen_tcp.trim().is_empty()
        && cfg.listen_socks.trim().is_empty()
        && cfg.listen_http.trim().is_empty()
    {
        return Err("listen tcp address is required".to_owned());
    }
    let engine = ProxyEngine::with_options(cfg, opts).map_err(|e| e.to_string())?;
    if args.snapshot_path.is_some() {
        if let Err(e) = engine.persist_current_snapshot() {
            warn!(error = %e, "failed to write initial route snapshot");
        }
    }
    Ok(engine)
}

pub struct RunningDaemon {
    pub engine: Arc<ProxyEngine>,
    pub data_plane: RunningDataPlane,
    pub control: Option<RunningControlServer>,
    pub prober: tokio::task::JoinHandle<()>,
}

pub async fn start_daemon(args: DaemonArgs) -> Result<RunningDaemon, String> {
    let token = args.resolve_control_token()?;
    let engine = init_engine(&args)?;
    let args_arc = Arc::new(args);
    let data_plane = start_data_plane(Arc::clone(&engine))
        .await
        .map_err(|e| e.to_string())?;
    let prober = spawn_background_prober(Arc::clone(&engine), data_plane.shutdown_signal());
    let control = match token {
        Some(t) => Some(start_control_server(Arc::clone(&engine), args_arc, t).await?),
        None => None,
    };
    Ok(RunningDaemon {
        engine,
        data_plane,
        control,
        prober,
    })
}
