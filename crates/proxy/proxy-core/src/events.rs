use crate::error::ProxyError;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use tokio::sync::broadcast;

pub const DEFAULT_EVENT_RING_CAPACITY: usize = 4_096;
const BROADCAST_CAPACITY: usize = 1_024;

/// Low-cardinality O(1) atomic metrics snapshot (no Prometheus/OTel dependency).
#[derive(Debug, Default)]
pub struct ProxyMetrics {
    pub tcp_accepted: AtomicU64,
    pub tcp_active: AtomicUsize,
    pub tcp_completed: AtomicU64,
    pub tcp_failed: AtomicU64,
    pub tcp_no_route: AtomicU64,
    pub tcp_exit_unavailable: AtomicU64,
    pub tcp_capacity_rejected: AtomicU64,
    pub tcp_self_destined_rejected: AtomicU64,
    pub tcp_oauth_blocked: AtomicU64,
    pub tcp_ambiguous_domain_rejected: AtomicU64,
    pub tcp_ambiguous_domain_sni_recovered: AtomicU64,
    pub tcp_ambiguous_domain_literal_fallback: AtomicU64,
    pub tcp_idle_closed: AtomicU64,
    pub explicit_socks_accepted: AtomicU64,
    pub explicit_http_accepted: AtomicU64,
    pub dial_attempts: AtomicU64,
    pub dial_retries: AtomicU64,
    pub dial_auth_failed: AtomicU64,
    pub dial_tls_verify_failed: AtomicU64,
    pub dial_timeouts: AtomicU64,
    pub bytes_tx: AtomicU64,
    pub bytes_rx: AtomicU64,
    pub dns_queries: AtomicU64,
    pub dns_cache_hits: AtomicU64,
    pub dns_cache_stale_hits: AtomicU64,
    pub dns_cache_misses: AtomicU64,
    pub dns_singleflight_coalesced: AtomicU64,
    pub dns_empty_overrides: AtomicU64,
    pub dns_servfail: AtomicU64,
    pub dns_inflight_rejected: AtomicU64,
    pub dns_upstream_errors: AtomicU64,
    pub dns_cache_evictions: AtomicU64,
    pub reloads_ok: AtomicU64,
    pub reloads_failed: AtomicU64,
    pub deltas_ok: AtomicU64,
    pub deltas_rejected: AtomicU64,
    pub probes_run: AtomicU64,
    pub probes_ok: AtomicU64,
    pub probes_failed: AtomicU64,
    pub probes_skipped_passive: AtomicU64,
    pub quarantine_suppressed_by_fleet: AtomicU64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MetricsSnapshot {
    pub tcp_accepted: u64,
    pub tcp_active: usize,
    pub tcp_completed: u64,
    pub tcp_failed: u64,
    pub tcp_no_route: u64,
    pub tcp_exit_unavailable: u64,
    pub tcp_capacity_rejected: u64,
    pub tcp_self_destined_rejected: u64,
    pub tcp_oauth_blocked: u64,
    pub tcp_ambiguous_domain_rejected: u64,
    #[serde(default)]
    pub tcp_ambiguous_domain_sni_recovered: u64,
    #[serde(default)]
    pub tcp_ambiguous_domain_literal_fallback: u64,
    pub tcp_idle_closed: u64,
    pub explicit_socks_accepted: u64,
    pub explicit_http_accepted: u64,
    pub dial_attempts: u64,
    pub dial_retries: u64,
    pub dial_auth_failed: u64,
    pub dial_tls_verify_failed: u64,
    pub dial_timeouts: u64,
    pub bytes_tx: u64,
    pub bytes_rx: u64,
    pub dns_queries: u64,
    pub dns_cache_hits: u64,
    pub dns_cache_stale_hits: u64,
    pub dns_cache_misses: u64,
    pub dns_singleflight_coalesced: u64,
    pub dns_empty_overrides: u64,
    pub dns_servfail: u64,
    pub dns_inflight_rejected: u64,
    pub dns_upstream_errors: u64,
    pub dns_cache_evictions: u64,
    pub reloads_ok: u64,
    pub reloads_failed: u64,
    pub deltas_ok: u64,
    pub deltas_rejected: u64,
    pub probes_run: u64,
    pub probes_ok: u64,
    pub probes_failed: u64,
    pub probes_skipped_passive: u64,
    pub quarantine_suppressed_by_fleet: u64,
}

impl ProxyMetrics {
    pub fn snapshot(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            tcp_accepted: self.tcp_accepted.load(Ordering::Relaxed),
            tcp_active: self.tcp_active.load(Ordering::Relaxed),
            tcp_completed: self.tcp_completed.load(Ordering::Relaxed),
            tcp_failed: self.tcp_failed.load(Ordering::Relaxed),
            tcp_no_route: self.tcp_no_route.load(Ordering::Relaxed),
            tcp_exit_unavailable: self.tcp_exit_unavailable.load(Ordering::Relaxed),
            tcp_capacity_rejected: self.tcp_capacity_rejected.load(Ordering::Relaxed),
            tcp_self_destined_rejected: self.tcp_self_destined_rejected.load(Ordering::Relaxed),
            tcp_oauth_blocked: self.tcp_oauth_blocked.load(Ordering::Relaxed),
            tcp_ambiguous_domain_rejected: self
                .tcp_ambiguous_domain_rejected
                .load(Ordering::Relaxed),
            tcp_ambiguous_domain_sni_recovered: self
                .tcp_ambiguous_domain_sni_recovered
                .load(Ordering::Relaxed),
            tcp_ambiguous_domain_literal_fallback: self
                .tcp_ambiguous_domain_literal_fallback
                .load(Ordering::Relaxed),
            tcp_idle_closed: self.tcp_idle_closed.load(Ordering::Relaxed),
            explicit_socks_accepted: self.explicit_socks_accepted.load(Ordering::Relaxed),
            explicit_http_accepted: self.explicit_http_accepted.load(Ordering::Relaxed),
            dial_attempts: self.dial_attempts.load(Ordering::Relaxed),
            dial_retries: self.dial_retries.load(Ordering::Relaxed),
            dial_auth_failed: self.dial_auth_failed.load(Ordering::Relaxed),
            dial_tls_verify_failed: self.dial_tls_verify_failed.load(Ordering::Relaxed),
            dial_timeouts: self.dial_timeouts.load(Ordering::Relaxed),
            bytes_tx: self.bytes_tx.load(Ordering::Relaxed),
            bytes_rx: self.bytes_rx.load(Ordering::Relaxed),
            dns_queries: self.dns_queries.load(Ordering::Relaxed),
            dns_cache_hits: self.dns_cache_hits.load(Ordering::Relaxed),
            dns_cache_stale_hits: self.dns_cache_stale_hits.load(Ordering::Relaxed),
            dns_cache_misses: self.dns_cache_misses.load(Ordering::Relaxed),
            dns_singleflight_coalesced: self.dns_singleflight_coalesced.load(Ordering::Relaxed),
            dns_empty_overrides: self.dns_empty_overrides.load(Ordering::Relaxed),
            dns_servfail: self.dns_servfail.load(Ordering::Relaxed),
            dns_inflight_rejected: self.dns_inflight_rejected.load(Ordering::Relaxed),
            dns_upstream_errors: self.dns_upstream_errors.load(Ordering::Relaxed),
            dns_cache_evictions: self.dns_cache_evictions.load(Ordering::Relaxed),
            reloads_ok: self.reloads_ok.load(Ordering::Relaxed),
            reloads_failed: self.reloads_failed.load(Ordering::Relaxed),
            deltas_ok: self.deltas_ok.load(Ordering::Relaxed),
            deltas_rejected: self.deltas_rejected.load(Ordering::Relaxed),
            probes_run: self.probes_run.load(Ordering::Relaxed),
            probes_ok: self.probes_ok.load(Ordering::Relaxed),
            probes_failed: self.probes_failed.load(Ordering::Relaxed),
            probes_skipped_passive: self.probes_skipped_passive.load(Ordering::Relaxed),
            quarantine_suppressed_by_fleet: self
                .quarantine_suppressed_by_fleet
                .load(Ordering::Relaxed),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyEventKind {
    ConfigReloaded,
    RoutesDeltaApplied,
    SnapshotRestored,
    ExitStateChanged,
    ExitDisabled,
    ExitEnabled,
    FleetSuspectEntered,
    FleetSuspectCleared,
    QuarantineSuppressed,
    ProbeCompleted,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProxyEvent {
    pub cursor: String,
    pub epoch: u64,
    pub seq: u64,
    pub ts_ms: u64,
    pub kind: ProxyEventKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_id: Option<String>,
    pub detail: serde_json::Value,
}

struct RingInner {
    epoch: u64,
    next_seq: u64,
    cap: usize,
    buf: VecDeque<ProxyEvent>,
}

/// Result of subscribing to `EventRingBuffer` with an optional `epoch:seq` cursor.
pub struct EventSubscription {
    pub replay: Vec<ProxyEvent>,
    pub rx: broadcast::Receiver<ProxyEvent>,
    pub epoch: u64,
    pub oldest_seq: u64,
    pub latest_seq: u64,
}

/// Bounded ring buffer of daemon events addressed by `epoch:seq` cursors.
pub struct EventRingBuffer {
    inner: Mutex<RingInner>,
    tx: broadcast::Sender<ProxyEvent>,
}

impl EventRingBuffer {
    pub fn new(epoch: u64, capacity: usize) -> Self {
        let cap = capacity.max(1);
        let (tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        Self {
            inner: Mutex::new(RingInner {
                epoch: epoch.max(1),
                next_seq: 1,
                cap,
                buf: VecDeque::with_capacity(cap.min(256)),
            }),
            tx,
        }
    }

    pub fn epoch(&self) -> u64 {
        self.inner.lock().epoch
    }

    pub fn bounds(&self) -> (u64, u64, u64) {
        let inner = self.inner.lock();
        let latest = inner.next_seq.saturating_sub(1);
        let oldest = inner.buf.front().map(|e| e.seq).unwrap_or(latest);
        (inner.epoch, oldest, latest)
    }

    pub fn push(
        &self,
        ts_ms: u64,
        kind: ProxyEventKind,
        exit_id: Option<String>,
        detail: serde_json::Value,
    ) -> ProxyEvent {
        let ev = {
            let mut inner = self.inner.lock();
            let seq = inner.next_seq;
            inner.next_seq = inner.next_seq.saturating_add(1);
            let epoch = inner.epoch;
            let ev = ProxyEvent {
                cursor: format!("{epoch}:{seq}"),
                epoch,
                seq,
                ts_ms,
                kind,
                exit_id,
                detail,
            };
            if inner.buf.len() >= inner.cap {
                inner.buf.pop_front();
            }
            inner.buf.push_back(ev.clone());
            ev
        };
        let _ = self.tx.send(ev.clone());
        ev
    }

    /// Replay events strictly after `after` (`"<epoch>:<seq>"`) and return a live broadcast receiver.
    /// Returns `ProxyError::SnapshotRequired` (mapped to HTTP 409) when the cursor is malformed,
    /// from another epoch, older than the retained ring window, or ahead of `latest_seq`.
    pub fn subscribe(&self, after: Option<&str>) -> Result<EventSubscription, ProxyError> {
        let inner = self.inner.lock();
        let epoch = inner.epoch;
        let latest = inner.next_seq.saturating_sub(1);
        let oldest = inner.buf.front().map(|e| e.seq).unwrap_or(0);

        let replay = match after.map(str::trim).filter(|s| !s.is_empty()) {
            None => inner.buf.iter().cloned().collect(),
            Some(cursor) => {
                let Some((ep_s, seq_s)) = cursor.split_once(':') else {
                    return Err(ProxyError::SnapshotRequired {
                        message: format!("invalid event cursor {cursor:?}"),
                        current_epoch: epoch,
                        oldest_seq: oldest,
                        latest_seq: latest,
                    });
                };
                let (Ok(cur_ep), Ok(cur_seq)) = (ep_s.parse::<u64>(), seq_s.parse::<u64>()) else {
                    return Err(ProxyError::SnapshotRequired {
                        message: format!("invalid event cursor {cursor:?}"),
                        current_epoch: epoch,
                        oldest_seq: oldest,
                        latest_seq: latest,
                    });
                };
                if cur_ep != epoch {
                    return Err(ProxyError::SnapshotRequired {
                        message: format!("cursor epoch {cur_ep} != current epoch {epoch}"),
                        current_epoch: epoch,
                        oldest_seq: oldest,
                        latest_seq: latest,
                    });
                }
                if cur_seq > latest {
                    return Err(ProxyError::SnapshotRequired {
                        message: format!("cursor seq {cur_seq} > latest seq {latest}"),
                        current_epoch: epoch,
                        oldest_seq: oldest,
                        latest_seq: latest,
                    });
                }
                if oldest > 0 && cur_seq < oldest.saturating_sub(1) {
                    return Err(ProxyError::SnapshotRequired {
                        message: format!(
                            "cursor seq {cur_seq} fell behind retained oldest seq {oldest}"
                        ),
                        current_epoch: epoch,
                        oldest_seq: oldest,
                        latest_seq: latest,
                    });
                }
                inner
                    .buf
                    .iter()
                    .filter(|e| e.seq > cur_seq)
                    .cloned()
                    .collect()
            }
        };

        let rx = self.tx.subscribe();
        Ok(EventSubscription {
            replay,
            rx,
            epoch,
            oldest_seq: oldest,
            latest_seq: latest,
        })
    }
}
