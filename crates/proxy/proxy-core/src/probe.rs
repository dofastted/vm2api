use crate::clock::jitter_ms;
use crate::dns::classify_tls_io_error;
use crate::error::ProxyError;
use crate::events::ProxyEventKind;
use crate::fsm::{FailureKind, ProbeEligibility};
use crate::router::{ExitState, OwnedHalfOpenGuard, ProxyEngine, failure_kind_from_error};
use rustls_pki_types::ServerName;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;
use tokio_rustls::TlsConnector;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProbeRequest {
    /// Specific exit IDs to probe; empty means all eligible exits.
    pub exit_ids: Vec<String>,
    /// Override probe `host:port` target.
    pub target: Option<String>,
    /// Override TLS SNI when performing TLS probe.
    pub tls_sni: Option<String>,
    /// Force active TLS probe even if exit does not set `tls_probe_required`.
    pub force_tls: bool,
    /// Ignore passive freshness skip (`now - last_ok_at < probe_interval`).
    pub force: bool,
    /// Allow a passing manual probe to clear `QUARANTINED` (NEVER clears `MANUALLY_DISABLED`!).
    pub allow_quarantine_recovery: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProbeResultItem {
    pub exit_id: String,
    pub skipped: bool,
    pub skip_reason: Option<String>,
    pub tls_checked: bool,
    pub ok: bool,
    pub latency_ms: u64,
    pub error: Option<String>,
    pub health_after: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProbeSummary {
    pub total: usize,
    pub probed: usize,
    pub ok: usize,
    pub failed: usize,
    pub skipped: usize,
    pub results: Vec<ProbeResultItem>,
}

/// Probe a single exit (L4 proxy handshake + optional mandatory `rustls` TLS verification
/// for lazy local forwarders like `127.0.0.1 -> sing-box`).
pub async fn probe_exit(
    engine: &Arc<ProxyEngine>,
    exit: &Arc<ExitState>,
    target: &str,
    tls_sni: &str,
    force_tls: bool,
    timeout: Duration,
    allow_quarantine_recovery: bool,
) -> ProbeResultItem {
    let start_ms = engine.clock.now_ms();
    if exit.fsm.is_manually_disabled() {
        return ProbeResultItem {
            exit_id: exit.exit_id.to_string(),
            skipped: true,
            skip_reason: Some("manually_disabled".to_owned()),
            tls_checked: false,
            ok: false,
            latency_ms: 0,
            error: None,
            health_after: exit.fsm.snapshot().health.label().to_owned(),
        };
    }

    let do_tls = force_tls || exit.tls_probe_required.load(Ordering::Relaxed);
    engine.metrics.probes_run.fetch_add(1, Ordering::Relaxed);
    let round = exit.fsm.round();

    let res: Result<(), ProxyError> = tokio::time::timeout(timeout, async {
        let tunnel = exit
            .dialer
            .dial(target, Some(timeout), Some(&engine.metrics))
            .await?;
        if do_tls {
            let server_name = ServerName::try_from(tls_sni.to_owned()).map_err(|e| {
                ProxyError::InvalidTarget(format!("invalid TLS SNI {tls_sni:?}: {e}"))
            })?;
            let connector = TlsConnector::from(Arc::clone(&engine.tls_config));
            let _tls = connector
                .connect(server_name, tunnel)
                .await
                .map_err(|e| classify_tls_io_error(e, tls_sni))?;
        }
        Ok(())
    })
    .await
    .unwrap_or_else(|_| Err(ProxyError::DialTimeout(format!("probe {target} timed out"))));

    let end_ms = engine.clock.now_ms();
    let latency_ms = end_ms.saturating_sub(start_ms);

    let (ok, error_str) = match res {
        Ok(()) => {
            engine.metrics.probes_ok.fetch_add(1, Ordering::Relaxed);
            // NOTE: `record_exit_success` strictly never resurrects `MANUALLY_DISABLED`.
            engine.record_exit_success(exit, allow_quarantine_recovery);
            (true, None)
        }
        Err(e) => {
            engine.metrics.probes_failed.fetch_add(1, Ordering::Relaxed);
            if e.is_tls_verify_failure() {
                engine
                    .metrics
                    .dial_tls_verify_failed
                    .fetch_add(1, Ordering::Relaxed);
            }
            let kind = failure_kind_from_error(&e).unwrap_or(FailureKind::Transport);
            let msg = e.to_string();
            engine.record_admitted_failure(exit, Some(round), kind, &msg);
            (false, Some(msg))
        }
    };

    let health_after = exit.fsm.snapshot().health.label().to_owned();
    engine.events.push(
        end_ms,
        ProxyEventKind::ProbeCompleted,
        Some(exit.exit_id.to_string()),
        serde_json::json!({
            "ok": ok,
            "tls_checked": do_tls,
            "latency_ms": latency_ms,
            "health_after": health_after,
            "error": error_str,
        }),
    );

    ProbeResultItem {
        exit_id: exit.exit_id.to_string(),
        skipped: false,
        skip_reason: None,
        tls_checked: do_tls,
        ok,
        latency_ms,
        error: error_str,
        health_after,
    }
}

/// Run a bounded-concurrency, passive-first probe pass over selected (or all) exits.
pub async fn run_probe_pass(engine: &Arc<ProxyEngine>, req: ProbeRequest) -> ProbeSummary {
    let snap = engine.snapshot_arc();
    let probe_cfg = snap.cfg.probe.clone();
    let target = req
        .target
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| probe_cfg.default_target.clone());
    let tls_sni = req
        .tls_sni
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| probe_cfg.default_tls_sni.clone());
    let timeout = Duration::from_millis(probe_cfg.timeout_ms.max(200));
    let concurrency = probe_cfg.concurrency.max(1);
    let interval_ms = probe_cfg.interval_ms;
    let now_ms = engine.clock.now_ms();

    let candidates: Vec<Arc<ExitState>> = if req.exit_ids.is_empty() {
        snap.exits.values().cloned().collect()
    } else {
        req.exit_ids
            .iter()
            .filter_map(|id| snap.exits.get(id.as_str()).cloned())
            .collect()
    };

    let total = candidates.len();
    let sem = Arc::new(Semaphore::new(concurrency));
    let mut set = JoinSet::new();
    let mut results = Vec::with_capacity(total);

    for exit in candidates {
        if exit.fsm.is_manually_disabled() {
            results.push(ProbeResultItem {
                exit_id: exit.exit_id.to_string(),
                skipped: true,
                skip_reason: Some("manually_disabled".to_owned()),
                tls_checked: false,
                ok: false,
                latency_ms: 0,
                error: None,
                health_after: "MANUALLY_DISABLED".to_owned(),
            });
            continue;
        }
        let acquired_half_open = if !req.force {
            match exit.fsm.try_claim_active_probe(now_ms, interval_ms) {
                ProbeEligibility::Proceed { acquired_half_open } => acquired_half_open,
                ProbeEligibility::Skip(reason) => {
                    if reason == "passive_fresh" {
                        engine
                            .metrics
                            .probes_skipped_passive
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    results.push(ProbeResultItem {
                        exit_id: exit.exit_id.to_string(),
                        skipped: true,
                        skip_reason: Some(reason.to_owned()),
                        tls_checked: false,
                        ok: false,
                        latency_ms: 0,
                        error: None,
                        health_after: exit.fsm.snapshot().health.label().to_owned(),
                    });
                    continue;
                }
            }
        } else {
            false
        };

        // Construct owned guard synchronously BEFORE `.await` / `set.spawn` so future
        // cancellation while queued on `sem` or dropping an unpolled `JoinSet` task
        // always releases `half_open_probe_in_flight`.
        let ho_guard = OwnedHalfOpenGuard::new(Arc::clone(&exit), acquired_half_open);

        // Acquire bounded semaphore permit BEFORE spawning to avoid queuing 5,000+ idle tasks.
        let Ok(permit) = Arc::clone(&sem).acquire_owned().await else {
            break;
        };
        let eng_c = Arc::clone(engine);
        let target_c = target.clone();
        let sni_c = tls_sni.clone();
        let force_tls = req.force_tls;
        let allow_q = req.allow_quarantine_recovery;
        set.spawn(async move {
            let _permit = permit;
            let mut ho_guard = ho_guard;
            let item = probe_exit(
                &eng_c, &exit, &target_c, &sni_c, force_tls, timeout, allow_q,
            )
            .await;
            if !item.skipped {
                ho_guard.disarm();
            }
            item
        });
    }

    while let Some(joined) = set.join_next().await {
        if let Ok(item) = joined {
            results.push(item);
        }
    }

    results.sort_by(|a, b| a.exit_id.cmp(&b.exit_id));
    let skipped = results.iter().filter(|r| r.skipped).count();
    let probed = results.len() - skipped;
    let ok = results.iter().filter(|r| !r.skipped && r.ok).count();
    let failed = results.iter().filter(|r| !r.skipped && !r.ok).count();

    ProbeSummary {
        total,
        probed,
        ok,
        failed,
        skipped,
        results,
    }
}

/// Spawn periodic jittered background prober (±`jitter_pct`%, default 20%).
pub fn spawn_background_prober(
    engine: Arc<ProxyEngine>,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let (enabled, interval_ms, jitter_pct) = {
                let snap = engine.snapshot();
                (
                    snap.cfg.probe.enabled,
                    snap.cfg.probe.interval_ms.max(1_000),
                    snap.cfg.probe.jitter_pct,
                )
            };
            let sleep_ms = if enabled {
                jitter_ms(interval_ms, jitter_pct)
            } else {
                5_000
            };
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(sleep_ms)) => {}
                res = shutdown.changed() => {
                    if res.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
            }
            if *shutdown.borrow() {
                break;
            }
            if engine.snapshot().cfg.probe.enabled {
                let _ = run_probe_pass(&engine, ProbeRequest::default()).await;
            }
        }
    })
}
