use crate::clock::{Clock, SystemClock};
use crate::config::{
    Config, EntityKind, FsmConfig, ParsedProxyUrl, PinMode, Route, constant_time_eq,
    parse_unmapped_ip, unmap_ip,
};
use crate::dialer::{ProxyDialer, build_tls_client_config};
use crate::dns::{
    DNS_REFRESH_TIMEOUT_MS, DnsCache, DnsCacheKey, DnsSingleflight, DomainTable, extract_query_key,
    maybe_empty_type_override, resolve_upstream_chain, restamp_reply_for_query,
};
use crate::error::ProxyError;
use crate::events::{
    DEFAULT_EVENT_RING_CAPACITY, EventRingBuffer, EventSubscription, MetricsSnapshot,
    ProxyEventKind, ProxyMetrics,
};
use crate::fsm::{ExitFsm, ExitFsmSnapshot, FailureKind, FleetCircuitBreaker, FleetStatus};
use crate::relay::{BufferPool, BufferPoolStats, InflightTracker};
use crate::snapshot::{
    RouteSnapshotFile, SNAPSHOT_SCHEMA_VERSION, load_snapshot, write_snapshot_atomic,
};
use arc_swap::ArcSwap;
use compact_str::CompactString;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::{info, warn};

/// Deduplicated upstream exit shared by all routes pointing at the same normalized proxy.
pub struct ExitState {
    pub exit_id: CompactString,
    pub canonical_key: CompactString,
    pub redacted_url: CompactString,
    pub bind_source_ip: Option<IpAddr>,
    pub dialer: ProxyDialer,
    pub tls_probe_required: AtomicBool,
    pub upstreams: ArcSwap<Vec<String>>,
    pub preferred_upstream: AtomicUsize,
    pub dns_cache: Arc<DnsCache>,
    pub dns_singleflight: Arc<DnsSingleflight>,
    pub domain_table: Arc<DomainTable>,
    pub fsm: ExitFsm,
    pub conn_sem: Arc<Semaphore>,
    pub active_conns: AtomicUsize,
    pub total_conns: AtomicU64,
    pub bytes_tx: AtomicU64,
    pub bytes_rx: AtomicU64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExitStats {
    pub exit_id: String,
    pub redacted_url: String,
    pub tls_probe_required: bool,
    pub fsm: ExitFsmSnapshot,
    pub active_conns: usize,
    pub total_conns: u64,
    pub bytes_tx: u64,
    pub bytes_rx: u64,
    pub dns_cache_entries: usize,
    pub domain_table_entries: usize,
    pub preferred_upstream_index: usize,
}

impl ExitState {
    pub fn stats(&self) -> ExitStats {
        ExitStats {
            exit_id: self.exit_id.to_string(),
            redacted_url: self.redacted_url.to_string(),
            tls_probe_required: self.tls_probe_required.load(Ordering::Relaxed),
            fsm: self.fsm.snapshot(),
            active_conns: self.active_conns.load(Ordering::Relaxed),
            total_conns: self.total_conns.load(Ordering::Relaxed),
            bytes_tx: self.bytes_tx.load(Ordering::Relaxed),
            bytes_rx: self.bytes_rx.load(Ordering::Relaxed),
            dns_cache_entries: self.dns_cache.len(),
            domain_table_entries: self.domain_table.len(),
            preferred_upstream_index: self.preferred_upstream.load(Ordering::Relaxed),
        }
    }
}

pub struct RouteEntry {
    pub vm_ip: Option<IpAddr>,
    pub route_key: Option<CompactString>,
    pub entity_id: Option<CompactString>,
    pub entity_kind: Option<EntityKind>,
    pub tenant_id: Option<CompactString>,
    pub pin_mode: PinMode,
    pub lease_epoch: u64,
    pub policy_blocked: bool,
    pub domain_forward: Option<bool>,
    pub dns_empty_types: Option<Arc<Vec<u16>>>,
    pub explicit_password: Option<String>,
    pub exit: Arc<ExitState>,
    pub entity_sem: Arc<Semaphore>,
}

/// Immutable routing snapshot swapped atomically via `ArcSwap`.
pub struct RoutingSnapshot {
    pub cfg: Config,
    pub config_epoch: u64,
    pub route_rev: u64,
    pub lease_epoch: u64,
    /// Always `None` whenever `routes` is non-empty (fail-closed structural guarantee).
    pub default_exit: Option<Arc<ExitState>>,
    pub by_ip: HashMap<IpAddr, Arc<RouteEntry>>,
    pub by_key: HashMap<CompactString, Arc<RouteEntry>>,
    pub exits: HashMap<CompactString, Arc<ExitState>>,
    exits_by_reuse_key: HashMap<ReuseKey, Arc<ExitState>>,
    pub upstreams: Arc<Vec<String>>,
    pub dns_empty_types: Vec<u16>,
    pub domain_forward: bool,
    pub dns_cache_disabled: bool,
    pub has_routes: bool,
    pub restored_from_snapshot: bool,
    /// O(1) maintained count of active exits (`!manually_disabled && !policy_blocked`).
    active_exits: AtomicUsize,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ReuseKey {
    exit_id: CompactString,
    canonical_hash: CompactString,
    bind_source_ip: Option<IpAddr>,
    allow_loopback_targets: bool,
}

impl RoutingSnapshot {
    /// Resolve route for transparent traffic by source IP (fail-closed).
    pub fn route_for_ip(&self, src: IpAddr) -> Result<ResolvedTarget, ProxyError> {
        let ip = unmap_ip(src);
        if self.has_routes {
            let entry = self.by_ip.get(&ip).ok_or_else(|| ProxyError::NoRoute {
                src: ip.to_string(),
                message: format!("no route for source {ip}"),
            })?;
            return Ok(ResolvedTarget {
                exit: Arc::clone(&entry.exit),
                entity_sem: Some(Arc::clone(&entry.entity_sem)),
                route_policy_blocked: entry.policy_blocked,
                domain_forward: entry.domain_forward.unwrap_or(self.domain_forward),
                dns_empty_types: entry.dns_empty_types.clone(),
            });
        }
        if let Some(def) = &self.default_exit {
            return Ok(ResolvedTarget {
                exit: Arc::clone(def),
                entity_sem: None,
                route_policy_blocked: self.cfg.policy_blocked,
                domain_forward: self.domain_forward,
                dns_empty_types: None,
            });
        }
        Err(ProxyError::NoRoute {
            src: ip.to_string(),
            message: "no default exit and no routes configured".to_owned(),
        })
    }

    /// Resolve and authenticate a route for explicit SOCKS5 / HTTP CONNECT listeners (fail-closed).
    ///
    /// - In multi-route mode (`has_routes == true`), lookup is strictly confined to `by_key`
    ///   (NEVER falls back to raw `self.exits`, preventing bypass of `policy_blocked` and `entity_sem`),
    ///   and requires a non-empty password matching `route.explicit_password` (if set) or
    ///   `cfg.explicit_auth_password` in constant time (`subtle`).
    /// - In single-exit mode (`has_routes == false`), if `cfg.explicit_auth_password` is configured,
    ///   constant-time password verification is also enforced.
    pub fn authenticate_explicit_route(
        &self,
        key: Option<&str>,
        password: Option<&str>,
    ) -> Result<ResolvedTarget, ProxyError> {
        let clean_key = key.map(str::trim).filter(|s| !s.is_empty());
        let provided_pw = password.unwrap_or("");
        let shared_pw = self
            .cfg
            .explicit_auth_password
            .as_deref()
            .filter(|s| !s.is_empty());

        if self.has_routes {
            let Some(k) = clean_key else {
                return Err(ProxyError::AuthFailed(
                    "explicit proxy username required in multi-route mode".to_owned(),
                ));
            };
            let entry = self.by_key.get(k).ok_or_else(|| ProxyError::NoRoute {
                src: k.to_owned(),
                message: format!("no route for key {k:?}"),
            })?;
            let expected_pw = entry
                .explicit_password
                .as_deref()
                .filter(|s| !s.is_empty())
                .or(shared_pw)
                .ok_or_else(|| {
                    ProxyError::AuthFailed(
                        "explicit proxy password not configured (fail-closed)".to_owned(),
                    )
                })?;
            if !constant_time_eq(expected_pw, provided_pw) {
                return Err(ProxyError::AuthFailed(
                    "invalid explicit proxy password".to_owned(),
                ));
            }
            return Ok(ResolvedTarget {
                exit: Arc::clone(&entry.exit),
                entity_sem: Some(Arc::clone(&entry.entity_sem)),
                route_policy_blocked: entry.policy_blocked,
                domain_forward: entry.domain_forward.unwrap_or(self.domain_forward),
                dns_empty_types: entry.dns_empty_types.clone(),
            });
        }

        if let Some(expected_pw) = shared_pw {
            if !constant_time_eq(expected_pw, provided_pw) {
                return Err(ProxyError::AuthFailed(
                    "invalid explicit proxy password".to_owned(),
                ));
            }
        }
        if let Some(def) = &self.default_exit {
            if let Some(k) = clean_key {
                if k != def.exit_id.as_str() && shared_pw.is_none() {
                    return Err(ProxyError::NoRoute {
                        src: k.to_owned(),
                        message: format!("no route for key {k:?}"),
                    });
                }
            }
            return Ok(ResolvedTarget {
                exit: Arc::clone(def),
                entity_sem: None,
                route_policy_blocked: self.cfg.policy_blocked,
                domain_forward: self.domain_forward,
                dns_empty_types: None,
            });
        }
        Err(ProxyError::NoRoute {
            src: clean_key.unwrap_or("<anonymous>").to_owned(),
            message: "no default exit and no routes configured".to_owned(),
        })
    }

    /// Resolve route metadata by key without password check (internal/read-only inspection).
    /// Strictly refuses falling back to bare `self.exits` when `has_routes == true`.
    pub fn route_for_key(&self, key: Option<&str>) -> Result<ResolvedTarget, ProxyError> {
        let clean = key.map(str::trim).filter(|s| !s.is_empty());
        if self.has_routes {
            let Some(k) = clean else {
                return Err(ProxyError::NoRoute {
                    src: "<anonymous>".to_owned(),
                    message: "explicit proxy routing key required when routes are configured"
                        .to_owned(),
                });
            };
            let entry = self.by_key.get(k).ok_or_else(|| ProxyError::NoRoute {
                src: k.to_owned(),
                message: format!("no route for key {k:?}"),
            })?;
            return Ok(ResolvedTarget {
                exit: Arc::clone(&entry.exit),
                entity_sem: Some(Arc::clone(&entry.entity_sem)),
                route_policy_blocked: entry.policy_blocked,
                domain_forward: entry.domain_forward.unwrap_or(self.domain_forward),
                dns_empty_types: entry.dns_empty_types.clone(),
            });
        }
        if let Some(def) = &self.default_exit {
            return Ok(ResolvedTarget {
                exit: Arc::clone(def),
                entity_sem: None,
                route_policy_blocked: self.cfg.policy_blocked,
                domain_forward: self.domain_forward,
                dns_empty_types: None,
            });
        }
        Err(ProxyError::NoRoute {
            src: clean.unwrap_or("<anonymous>").to_owned(),
            message: "no default exit and no routes configured".to_owned(),
        })
    }

    pub fn requires_explicit_auth(&self) -> bool {
        self.has_routes
            || self
                .cfg
                .explicit_auth_password
                .as_deref()
                .is_some_and(|s| !s.is_empty())
    }

    /// O(1) active exit count (no full-table traversal or per-exit Mutex lock on hot paths).
    pub fn active_exit_count(&self) -> usize {
        self.active_exits.load(Ordering::Acquire)
    }

    fn recompute_active_exits(&self) {
        let count = self.exits.values().filter(|e| e.fsm.is_active()).count();
        self.active_exits.store(count, Ordering::Release);
        // Runs on every committed snapshot, so reused exits follow the new exit count.
        let sole = self.exits.len() == 1;
        for exit in self.exits.values() {
            exit.fsm.set_sole_exit(sole);
        }
    }

    fn adjust_active_exits(&self, was_active: bool, is_active: bool) {
        match (was_active, is_active) {
            (true, false) => {
                let _ = self
                    .active_exits
                    .fetch_update(Ordering::AcqRel, Ordering::Acquire, |v| {
                        Some(v.saturating_sub(1))
                    });
            }
            (false, true) => {
                self.active_exits.fetch_add(1, Ordering::AcqRel);
            }
            _ => {}
        }
    }
}

pub struct ResolvedTarget {
    pub exit: Arc<ExitState>,
    pub entity_sem: Option<Arc<Semaphore>>,
    pub route_policy_blocked: bool,
    pub domain_forward: bool,
    pub dns_empty_types: Option<Arc<Vec<u16>>>,
}

impl ResolvedTarget {
    /// Effective `dns_empty_types` for this route (`Some(&[])` overrides non-empty top-level list).
    pub fn effective_dns_empty_types<'a>(&'a self, fallback: &'a [u16]) -> &'a [u16] {
        self.dns_empty_types
            .as_deref()
            .map(Vec::as_slice)
            .unwrap_or(fallback)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReloadReceipt {
    pub ok: bool,
    pub epoch: u64,
    pub rev: u64,
    pub lease_epoch: u64,
    pub routes: usize,
    pub exits: usize,
    pub preserved_exits: usize,
    pub restored_from_snapshot: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RouteRemoveSelector {
    pub vm_ip: Option<String>,
    pub route_key: Option<String>,
    pub entity_id: Option<String>,
    pub lease_epoch: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RouteDeltaRequest {
    pub config_epoch: u64,
    pub lease_epoch: u64,
    /// Marks this delta as coming from an authoritative control-plane sync,
    /// lifting `restored_from_snapshot` renew-only mode.
    pub authoritative_sync: bool,
    pub upserts: Vec<Route>,
    pub removes: Vec<RouteRemoveSelector>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HealthPayload {
    pub ok: bool,
    pub status: &'static str,
    pub epoch: u64,
    pub rev: u64,
    pub lease_epoch: u64,
    pub routes: usize,
    pub exits: usize,
    pub active_conns: usize,
    pub restored_from_snapshot: bool,
    pub offline_renew_only: bool,
    pub fleet: FleetStatus,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StatsPayload {
    pub epoch: u64,
    pub rev: u64,
    pub lease_epoch: u64,
    pub routes: usize,
    pub exits_count: usize,
    pub dns_cache_global_entries: usize,
    pub dns_inflight_available: usize,
    pub restored_from_snapshot: bool,
    pub fleet: FleetStatus,
    pub buffer_pool: BufferPoolStats,
    pub metrics: MetricsSnapshot,
    pub exits: Vec<ExitStats>,
}

/// Optional engine tuning / dependency injection for tests.
pub struct EngineOptions {
    pub clock: Arc<dyn Clock>,
    pub snapshot_path: Option<PathBuf>,
    pub event_ring_capacity: usize,
    pub tls_roots: Option<rustls::RootCertStore>,
    pub restored_from_snapshot: bool,
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            clock: Arc::new(SystemClock),
            snapshot_path: None,
            event_ring_capacity: DEFAULT_EVENT_RING_CAPACITY,
            tls_roots: None,
            restored_from_snapshot: false,
        }
    }
}

/// Core multi-entity proxy engine holding lock-free `ArcSwap<RoutingSnapshot>`,
/// shared buffer pool, DNS inflight semaphore, fleet circuit breaker, and events.
pub struct ProxyEngine {
    snapshot: ArcSwap<RoutingSnapshot>,
    reload_mu: Mutex<()>,
    pub clock: Arc<dyn Clock>,
    pub metrics: Arc<ProxyMetrics>,
    pub events: Arc<EventRingBuffer>,
    pub fleet: Arc<FleetCircuitBreaker>,
    pub buffer_pool: Arc<BufferPool>,
    pub global_conn_sem: Arc<Semaphore>,
    pub dns_inflight_sem: Arc<Semaphore>,
    pub dns_cache_global_count: Arc<AtomicUsize>,
    pub inflight: Arc<InflightTracker>,
    pub tls_config: Arc<rustls::ClientConfig>,
    snapshot_path: Option<PathBuf>,
    fixed_listen_tcp: String,
    fixed_listen_dns: String,
    fixed_listen_socks: String,
    fixed_listen_http: String,
}

pub struct ConnPermits {
    _global: OwnedSemaphorePermit,
    _exit: OwnedSemaphorePermit,
    _entity: Option<OwnedSemaphorePermit>,
}

impl ProxyEngine {
    pub fn new(cfg: Config) -> Result<Arc<Self>, ProxyError> {
        Self::with_options(cfg, EngineOptions::default())
    }

    /// Boot from a persisted `0600` `last_known_good` snapshot (sets `restored_from_snapshot=true`).
    pub fn from_snapshot_file(
        path: &Path,
        mut opts: EngineOptions,
    ) -> Result<Arc<Self>, ProxyError> {
        let mut snap = load_snapshot(path)?;
        snap.config.config_epoch = snap.config.config_epoch.max(snap.config_epoch);
        snap.config.route_rev = snap.config.route_rev.max(snap.route_rev);
        snap.config.lease_epoch = snap.config.lease_epoch.max(snap.lease_epoch);
        snap.config.offline_renew_only = snap.offline_renew_only;
        if opts.snapshot_path.is_none() {
            opts.snapshot_path = Some(path.to_path_buf());
        }
        opts.restored_from_snapshot = true;
        let engine = Self::with_options(snap.config, opts)?;
        let cur = engine.snapshot();
        engine.events.push(
            engine.clock.now_ms(),
            ProxyEventKind::SnapshotRestored,
            None,
            serde_json::json!({
                "path": path.display().to_string(),
                "epoch": cur.config_epoch,
                "rev": cur.route_rev,
                "lease_epoch": cur.lease_epoch,
                "routes": cur.cfg.routes.len(),
                "exits": cur.exits.len(),
                "offline_renew_only": cur.cfg.offline_renew_only,
            }),
        );
        Ok(engine)
    }

    pub fn with_options(cfg: Config, opts: EngineOptions) -> Result<Arc<Self>, ProxyError> {
        let now_ms = opts.clock.now_ms();
        let dns_cache_global_count = Arc::new(AtomicUsize::new(0));
        let initial_epoch = cfg.config_epoch.max(1);
        let initial_rev = cfg.route_rev.max(1);
        let initial_lease = cfg.lease_epoch;
        let (routing, _, pending) = build_snapshot(
            cfg.clone(),
            None,
            initial_epoch,
            initial_rev,
            initial_lease,
            opts.restored_from_snapshot,
            now_ms,
            &dns_cache_global_count,
        )?;
        commit_pending_exit_mutations(pending, now_ms);
        routing.recompute_active_exits();

        let events = Arc::new(EventRingBuffer::new(
            initial_epoch,
            opts.event_ring_capacity,
        ));
        let fleet = Arc::new(FleetCircuitBreaker::new(&cfg.fsm));
        let buffer_pool = BufferPool::new(cfg.buffer_size, cfg.buffer_pool_max);
        let global_conn_sem = Arc::new(Semaphore::new(cfg.max_conns_global.max(1)));
        let dns_inflight_sem = Arc::new(Semaphore::new(cfg.dns_max_inflight.max(1)));
        let tls_config = build_tls_client_config(opts.tls_roots);

        let fixed_listen_tcp = cfg.listen_tcp.clone();
        let fixed_listen_dns = cfg.listen_dns.clone();
        let fixed_listen_socks = cfg.listen_socks.clone();
        let fixed_listen_http = cfg.listen_http.clone();

        Ok(Arc::new(Self {
            snapshot: ArcSwap::from_pointee(routing),
            reload_mu: Mutex::new(()),
            clock: opts.clock,
            metrics: Arc::new(ProxyMetrics::default()),
            events,
            fleet,
            buffer_pool,
            global_conn_sem,
            dns_inflight_sem,
            dns_cache_global_count,
            inflight: InflightTracker::new(),
            tls_config,
            snapshot_path: opts.snapshot_path,
            fixed_listen_tcp,
            fixed_listen_dns,
            fixed_listen_socks,
            fixed_listen_http,
        }))
    }

    pub fn snapshot(&self) -> arc_swap::Guard<Arc<RoutingSnapshot>> {
        self.snapshot.load()
    }

    pub fn snapshot_arc(&self) -> Arc<RoutingSnapshot> {
        self.snapshot.load_full()
    }

    /// Atomically replace full config while preserving unchanged `ExitState`s
    /// (DNS cache, `domain_table`, FSM health, counters, sticky DNS upstream).
    /// On validation error, leaves the live `ArcSwap` untouched (fail-closed).
    pub fn apply_full_config(&self, cfg: Config) -> Result<ReloadReceipt, ProxyError> {
        let _guard = self.reload_mu.lock();
        let old = self.snapshot.load_full();

        if cfg.listen_tcp != self.fixed_listen_tcp
            || cfg.listen_dns != self.fixed_listen_dns
            || cfg.listen_socks != self.fixed_listen_socks
            || cfg.listen_http != self.fixed_listen_http
        {
            self.metrics.reloads_failed.fetch_add(1, Ordering::Relaxed);
            return Err(ProxyError::InvalidConfig(format!(
                "reload cannot change listen addresses (tcp {}->{} dns {}->{})",
                self.fixed_listen_tcp, cfg.listen_tcp, self.fixed_listen_dns, cfg.listen_dns
            )));
        }

        if cfg.config_epoch > 0 && cfg.config_epoch < old.config_epoch {
            self.metrics.reloads_failed.fetch_add(1, Ordering::Relaxed);
            return Err(ProxyError::StaleEpoch(format!(
                "config_epoch {} < current {}",
                cfg.config_epoch, old.config_epoch
            )));
        }
        if cfg.lease_epoch > 0 && cfg.lease_epoch < old.lease_epoch {
            self.metrics.reloads_failed.fetch_add(1, Ordering::Relaxed);
            return Err(ProxyError::StaleEpoch(format!(
                "lease_epoch {} < current {}",
                cfg.lease_epoch, old.lease_epoch
            )));
        }

        let next_epoch = if cfg.config_epoch > old.config_epoch {
            cfg.config_epoch
        } else {
            old.config_epoch
        };
        let next_rev = old.route_rev.saturating_add(1).max(cfg.route_rev);
        let next_lease = old.lease_epoch.max(cfg.lease_epoch);
        let now_ms = self.clock.now_ms();

        let (next, preserved_exits, pending) = match build_snapshot(
            cfg,
            Some(&old),
            next_epoch,
            next_rev,
            next_lease,
            false,
            now_ms,
            &self.dns_cache_global_count,
        ) {
            Ok(v) => v,
            Err(e) => {
                self.metrics.reloads_failed.fetch_add(1, Ordering::Relaxed);
                return Err(e);
            }
        };

        let receipt = ReloadReceipt {
            ok: true,
            epoch: next.config_epoch,
            rev: next.route_rev,
            lease_epoch: next.lease_epoch,
            routes: next.cfg.routes.len(),
            exits: next.exits.len(),
            preserved_exits,
            restored_from_snapshot: next.restored_from_snapshot,
        };

        if let Err(e) = self.persist_snapshot_if_configured(&next, now_ms) {
            self.metrics.reloads_failed.fetch_add(1, Ordering::Relaxed);
            return Err(e);
        }
        // Transactional commit: only mutate reused live ExitStates and fleet config
        // AFTER full validation AND durable snapshot write have both succeeded.
        commit_pending_exit_mutations(pending, now_ms);
        next.recompute_active_exits();
        self.fleet.update_config(&next.cfg.fsm);
        self.snapshot.store(Arc::new(next));
        self.metrics.reloads_ok.fetch_add(1, Ordering::Relaxed);

        self.events.push(
            now_ms,
            ProxyEventKind::ConfigReloaded,
            None,
            serde_json::to_value(&receipt).unwrap_or(serde_json::Value::Null),
        );
        info!(
            epoch = receipt.epoch,
            rev = receipt.rev,
            routes = receipt.routes,
            exits = receipt.exits,
            preserved_exits = receipt.preserved_exits,
            "kin-proxy reloaded config"
        );
        Ok(receipt)
    }

    /// Incrementally upsert/remove routes with `config_epoch` and `lease_epoch` fencing.
    /// Untouched `ExitState`s keep their full DNS cache, FSM health, and counters.
    pub fn apply_delta(&self, req: RouteDeltaRequest) -> Result<ReloadReceipt, ProxyError> {
        let _guard = self.reload_mu.lock();
        let old = self.snapshot.load_full();

        if req.config_epoch > 0 && req.config_epoch < old.config_epoch {
            self.metrics.deltas_rejected.fetch_add(1, Ordering::Relaxed);
            return Err(ProxyError::StaleEpoch(format!(
                "delta config_epoch {} < current {}",
                req.config_epoch, old.config_epoch
            )));
        }
        if old.lease_epoch > 0 && req.lease_epoch < old.lease_epoch {
            self.metrics.deltas_rejected.fetch_add(1, Ordering::Relaxed);
            return Err(ProxyError::StaleEpoch(format!(
                "delta lease_epoch {} < current {} (omitted lease_epoch=0 is rejected once fenced)",
                req.lease_epoch, old.lease_epoch
            )));
        }

        let enforce_renew_only =
            old.restored_from_snapshot && old.cfg.offline_renew_only && !req.authoritative_sync;

        let mut next_routes = old.cfg.routes.clone();

        // Apply removes with per-route lease_epoch fencing.
        for rem in &req.removes {
            let rem_ip = match rem
                .vm_ip
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw) => Some(parse_unmapped_ip(raw)?),
                None => None,
            };
            let rem_key = rem
                .route_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let rem_entity = rem
                .entity_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if rem_ip.is_none() && rem_key.is_none() && rem_entity.is_none() {
                self.metrics.deltas_rejected.fetch_add(1, Ordering::Relaxed);
                return Err(ProxyError::InvalidConfig(
                    "delta remove selector requires vm_ip, route_key, or entity_id".to_owned(),
                ));
            }
            let effective_lease = if rem.lease_epoch > 0 {
                rem.lease_epoch
            } else {
                req.lease_epoch
            };
            for r in &next_routes {
                if route_matches_selector(r, rem_ip, rem_key, rem_entity)
                    && r.lease_epoch > 0
                    && effective_lease < r.lease_epoch
                {
                    self.metrics.deltas_rejected.fetch_add(1, Ordering::Relaxed);
                    return Err(ProxyError::StaleEpoch(format!(
                        "remove lease_epoch {} < route lease_epoch {}",
                        effective_lease, r.lease_epoch
                    )));
                }
            }
            next_routes.retain(|r| !route_matches_selector(r, rem_ip, rem_key, rem_entity));
        }

        // Apply upserts with per-route lease_epoch fencing and offline renew-only guard.
        for mut incoming in req.upserts {
            let inc_ip = if incoming.vm_ip.trim().is_empty() {
                None
            } else {
                Some(parse_unmapped_ip(&incoming.vm_ip)?)
            };
            let inc_key = incoming
                .route_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let inc_entity = incoming
                .entity_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);

            let effective_lease = if incoming.lease_epoch > 0 {
                incoming.lease_epoch
            } else {
                req.lease_epoch
            };
            if incoming.lease_epoch == 0 && req.lease_epoch > 0 {
                incoming.lease_epoch = req.lease_epoch;
            }

            let existing_idx = next_routes.iter().position(|r| {
                if let Some(ip) = inc_ip {
                    if !r.vm_ip.trim().is_empty() && parse_unmapped_ip(&r.vm_ip).ok() == Some(ip) {
                        return true;
                    }
                }
                if let Some(ref k) = inc_key {
                    if r.route_key.as_deref().map(str::trim) == Some(k.as_str()) {
                        return true;
                    }
                }
                if inc_ip.is_none() && inc_key.is_none() {
                    if let Some(ref eid) = inc_entity {
                        if r.entity_id.as_deref().map(str::trim) == Some(eid.as_str()) {
                            return true;
                        }
                    }
                }
                false
            });

            match existing_idx {
                Some(idx) => {
                    let existing_lease = next_routes[idx].lease_epoch;
                    if existing_lease > 0 && effective_lease < existing_lease {
                        self.metrics.deltas_rejected.fetch_add(1, Ordering::Relaxed);
                        return Err(ProxyError::StaleEpoch(format!(
                            "upsert lease_epoch {} < existing route lease_epoch {}",
                            effective_lease, existing_lease
                        )));
                    }
                    next_routes[idx] = incoming;
                }
                None => {
                    if enforce_renew_only {
                        self.metrics.deltas_rejected.fetch_add(1, Ordering::Relaxed);
                        return Err(ProxyError::OfflineRenewOnly(
                            "refusing new route binding while restored from offline snapshot without authoritative_sync".to_owned(),
                        ));
                    }
                    next_routes.push(incoming);
                }
            }
        }

        let mut next_cfg = old.cfg.clone();
        next_cfg.routes = next_routes;
        // Delta removing the last route transitions cleanly to fail-closed empty state.
        if next_cfg.routes.is_empty() && next_cfg.proxy_url.trim().is_empty() {
            next_cfg.allow_empty_routes = true;
        }
        let next_epoch = old.config_epoch.max(req.config_epoch);
        let next_rev = old.route_rev.saturating_add(1);
        let next_lease = old.lease_epoch.max(req.lease_epoch);
        let next_restored = if req.authoritative_sync {
            false
        } else {
            old.restored_from_snapshot
        };
        let now_ms = self.clock.now_ms();

        let (next, preserved_exits, pending) = match build_snapshot(
            next_cfg,
            Some(&old),
            next_epoch,
            next_rev,
            next_lease,
            next_restored,
            now_ms,
            &self.dns_cache_global_count,
        ) {
            Ok(v) => v,
            Err(e) => {
                self.metrics.deltas_rejected.fetch_add(1, Ordering::Relaxed);
                return Err(e);
            }
        };

        let receipt = ReloadReceipt {
            ok: true,
            epoch: next.config_epoch,
            rev: next.route_rev,
            lease_epoch: next.lease_epoch,
            routes: next.cfg.routes.len(),
            exits: next.exits.len(),
            preserved_exits,
            restored_from_snapshot: next.restored_from_snapshot,
        };

        if let Err(e) = self.persist_snapshot_if_configured(&next, now_ms) {
            self.metrics.deltas_rejected.fetch_add(1, Ordering::Relaxed);
            return Err(e);
        }
        commit_pending_exit_mutations(pending, now_ms);
        next.recompute_active_exits();
        self.snapshot.store(Arc::new(next));
        self.metrics.deltas_ok.fetch_add(1, Ordering::Relaxed);

        self.events.push(
            now_ms,
            ProxyEventKind::RoutesDeltaApplied,
            None,
            serde_json::to_value(&receipt).unwrap_or(serde_json::Value::Null),
        );
        Ok(receipt)
    }

    pub fn persist_current_snapshot(&self) -> Result<(), ProxyError> {
        let _guard = self.reload_mu.lock();
        let cur = self.snapshot.load_full();
        self.persist_snapshot_if_configured(&cur, self.clock.now_ms())
    }

    fn persist_snapshot_if_configured(
        &self,
        snap: &RoutingSnapshot,
        now_ms: u64,
    ) -> Result<(), ProxyError> {
        let Some(path) = &self.snapshot_path else {
            return Ok(());
        };
        let mut cfg = snap.cfg.clone();
        cfg.config_epoch = snap.config_epoch;
        cfg.route_rev = snap.route_rev;
        cfg.lease_epoch = snap.lease_epoch;
        let file = RouteSnapshotFile {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            saved_at_ms: now_ms,
            node_id: cfg.node_id.clone(),
            config_epoch: snap.config_epoch,
            route_rev: snap.route_rev,
            lease_epoch: snap.lease_epoch,
            offline_renew_only: cfg.offline_renew_only,
            config: cfg,
        };
        write_snapshot_atomic(path, &file)
    }

    pub fn set_exit_policy_blocked(
        &self,
        exit_id: &str,
        blocked: bool,
    ) -> Result<ExitFsmSnapshot, ProxyError> {
        let snap = self.snapshot();
        let exit = snap
            .exits
            .get(exit_id)
            .ok_or_else(|| ProxyError::ExitNotFound(exit_id.to_owned()))?;
        let (was_active, is_active) = exit.fsm.set_policy_blocked(blocked);
        snap.adjust_active_exits(was_active, is_active);
        Ok(exit.fsm.snapshot())
    }

    pub fn disable_exit(&self, exit_id: &str) -> Result<ExitFsmSnapshot, ProxyError> {
        let snap = self.snapshot();
        let exit = snap
            .exits
            .get(exit_id)
            .ok_or_else(|| ProxyError::ExitNotFound(exit_id.to_owned()))?;
        let now_ms = self.clock.now_ms();
        let outcome = exit.fsm.manual_disable(now_ms);
        snap.adjust_active_exits(outcome.was_active, outcome.is_active);
        self.events.push(
            now_ms,
            ProxyEventKind::ExitDisabled,
            Some(exit_id.to_owned()),
            serde_json::json!({
                "prev": outcome.prev.label(),
                "next": outcome.next.label(),
            }),
        );
        Ok(exit.fsm.snapshot())
    }

    pub fn enable_exit(&self, exit_id: &str) -> Result<ExitFsmSnapshot, ProxyError> {
        let snap = self.snapshot();
        let exit = snap
            .exits
            .get(exit_id)
            .ok_or_else(|| ProxyError::ExitNotFound(exit_id.to_owned()))?;
        let now_ms = self.clock.now_ms();
        let outcome = exit.fsm.manual_enable(now_ms);
        snap.adjust_active_exits(outcome.was_active, outcome.is_active);
        self.events.push(
            now_ms,
            ProxyEventKind::ExitEnabled,
            Some(exit_id.to_owned()),
            serde_json::json!({
                "prev": outcome.prev.label(),
                "next": outcome.next.label(),
            }),
        );
        Ok(exit.fsm.snapshot())
    }

    /// Record passive or probe success against `exit`, emitting state transition events.
    /// `MANUALLY_DISABLED` exits are NEVER resurrected.
    pub fn record_exit_success(&self, exit: &ExitState, allow_quarantine_recovery: bool) {
        let now_ms = self.clock.now_ms();
        let outcome = exit.fsm.record_success(now_ms, allow_quarantine_recovery);
        if outcome.prev != outcome.next {
            self.events.push(
                now_ms,
                ProxyEventKind::ExitStateChanged,
                Some(exit.exit_id.to_string()),
                serde_json::json!({
                    "prev": outcome.prev.label(),
                    "next": outcome.next.label(),
                    "trigger": "success",
                }),
            );
        }
        let active = self.snapshot().active_exit_count();
        let (_, fleet_transition) = self.fleet.evaluate(now_ms, active);
        if fleet_transition == Some(false) {
            self.events.push(
                now_ms,
                ProxyEventKind::FleetSuspectCleared,
                None,
                serde_json::json!({ "active_exits": active }),
            );
        }
    }

    /// Record passive or probe failure against `exit`, coordinating `FleetCircuitBreaker`.
    pub fn record_exit_failure(&self, exit: &ExitState, kind: FailureKind, message: &str) {
        self.record_admitted_failure(exit, None, kind, message);
    }

    /// `record_exit_failure` for a request admitted at `ExitFsm::round`.
    pub(crate) fn record_admitted_failure(
        &self,
        exit: &ExitState,
        round: Option<u64>,
        kind: FailureKind,
        message: &str,
    ) {
        let now_ms = self.clock.now_ms();
        let active = self.snapshot().active_exit_count();
        let (suspect, fleet_transition) = self.fleet.record_failure(&exit.exit_id, now_ms, active);
        if let Some(entered) = fleet_transition {
            let ev_kind = if entered {
                ProxyEventKind::FleetSuspectEntered
            } else {
                ProxyEventKind::FleetSuspectCleared
            };
            self.events.push(
                now_ms,
                ev_kind,
                Some(exit.exit_id.to_string()),
                serde_json::json!({ "active_exits": active }),
            );
        }

        let outcome = exit
            .fsm
            .record_failure_from(round, now_ms, kind, message, suspect);
        if outcome.quarantine_suppressed {
            self.metrics
                .quarantine_suppressed_by_fleet
                .fetch_add(1, Ordering::Relaxed);
            self.events.push(
                now_ms,
                ProxyEventKind::QuarantineSuppressed,
                Some(exit.exit_id.to_string()),
                serde_json::json!({
                    "reason": kind.as_str(),
                    "active_exits": active,
                }),
            );
        }
        if outcome.prev != outcome.next {
            self.events.push(
                now_ms,
                ProxyEventKind::ExitStateChanged,
                Some(exit.exit_id.to_string()),
                serde_json::json!({
                    "prev": outcome.prev.label(),
                    "next": outcome.next.label(),
                    "reason": kind.as_str(),
                    "fleet_suspect": suspect,
                }),
            );
        }
    }

    pub fn try_acquire_conn_permits(
        &self,
        target: &ResolvedTarget,
    ) -> Result<ConnPermits, ProxyError> {
        let global = self
            .global_conn_sem
            .clone()
            .try_acquire_owned()
            .map_err(|_| {
                self.metrics
                    .tcp_capacity_rejected
                    .fetch_add(1, Ordering::Relaxed);
                ProxyError::CapacityExceeded { scope: "global" }
            })?;
        let exit = target
            .exit
            .conn_sem
            .clone()
            .try_acquire_owned()
            .map_err(|_| {
                self.metrics
                    .tcp_capacity_rejected
                    .fetch_add(1, Ordering::Relaxed);
                ProxyError::CapacityExceeded { scope: "exit" }
            })?;
        let entity = match &target.entity_sem {
            Some(sem) => Some(sem.clone().try_acquire_owned().map_err(|_| {
                self.metrics
                    .tcp_capacity_rejected
                    .fetch_add(1, Ordering::Relaxed);
                ProxyError::CapacityExceeded { scope: "entity" }
            })?),
            None => None,
        };
        Ok(ConnPermits {
            _global: global,
            _exit: exit,
            _entity: entity,
        })
    }

    /// Resolve a DNS query from `src_ip` (or default exit when single-exit mode).
    /// Fail-closed when routes are configured and `src_ip` is unknown or exit unavailable.
    pub async fn resolve_dns(
        self: &Arc<Self>,
        query: &[u8],
        src_ip: Option<IpAddr>,
    ) -> Result<Vec<u8>, ProxyError> {
        self.metrics.dns_queries.fetch_add(1, Ordering::Relaxed);
        let snap = self.snapshot_arc();
        let target = match src_ip {
            Some(ip) => snap.route_for_ip(ip)?,
            None => {
                if snap.has_routes {
                    return Err(ProxyError::NoRoute {
                        src: "<none>".to_owned(),
                        message: format!(
                            "resolve without a source address while {} routes are configured",
                            snap.cfg.routes.len()
                        ),
                    });
                }
                match &snap.default_exit {
                    Some(def) => ResolvedTarget {
                        exit: Arc::clone(def),
                        entity_sem: None,
                        route_policy_blocked: snap.cfg.policy_blocked,
                        domain_forward: snap.domain_forward,
                        dns_empty_types: None,
                    },
                    None => {
                        return Err(ProxyError::NoRoute {
                            src: "<none>".to_owned(),
                            message: "no default exit configured".to_owned(),
                        });
                    }
                }
            }
        };

        let now_ms = self.clock.now_ms();
        if target.route_policy_blocked {
            return Err(ProxyError::ExitUnavailable {
                exit_id: target.exit.exit_id.to_string(),
                reason: "policy_blocked".to_owned(),
            });
        }
        let round = target.exit.fsm.round();
        let admission = match target.exit.fsm.check_admissible(now_ms) {
            Ok(p) => p,
            Err(reason) => {
                return Err(ProxyError::ExitUnavailable {
                    exit_id: target.exit.exit_id.to_string(),
                    reason: reason.to_owned(),
                });
            }
        };
        let mut half_open_guard = HalfOpenGuard::new(&target.exit, admission.acquired_half_open);

        // Evaluated BEFORE `dns_cache.lookup` so routes sharing the same `exit_id`
        // never contaminate each other's per-route `dns_empty_types` policy.
        let empty_types = target.effective_dns_empty_types(&snap.dns_empty_types);
        if let Some(reply) = maybe_empty_type_override(query, empty_types)? {
            self.metrics
                .dns_empty_overrides
                .fetch_add(1, Ordering::Relaxed);
            return Ok(reply);
        }

        let cache_key_pair = extract_query_key(query);
        let cacheable = cache_key_pair.is_some() && !snap.dns_cache_disabled;
        let attempt_timeout = snap.cfg.dns_attempt_timeout();

        if let Some((ref parsed, ref key)) = cache_key_pair {
            if cacheable {
                if let Some((reply, stale)) =
                    target.exit.dns_cache.lookup(key, query, parsed, now_ms)
                {
                    if stale {
                        self.metrics
                            .dns_cache_stale_hits
                            .fetch_add(1, Ordering::Relaxed);
                        if self.spawn_dns_refresh(
                            Arc::clone(&target.exit),
                            key.clone(),
                            parsed.header.id,
                            query.to_vec(),
                            attempt_timeout,
                            target.domain_forward,
                        ) {
                            half_open_guard.upstream_tried();
                        }
                    } else {
                        self.metrics.dns_cache_hits.fetch_add(1, Ordering::Relaxed);
                    }
                    if target.domain_forward {
                        target.exit.domain_table.observe(&reply, now_ms);
                    }
                    return Ok(reply);
                }
            }
            self.metrics
                .dns_cache_misses
                .fetch_add(1, Ordering::Relaxed);

            // Cold-miss singleflight: coalesce concurrent identical queries on the same exit.
            let engine_ref = Arc::clone(self);
            let exit_ref = Arc::clone(&target.exit);
            let q_vec = query.to_vec();
            let q_id = parsed.header.id;
            let store_key = key.clone();
            let domain_fwd = target.domain_forward;
            let (res, coalesced) = target
                .exit
                .dns_singleflight
                .execute(key.clone(), move || async move {
                    let upstreams = exit_ref.upstreams.load_full();
                    let raw = resolve_upstream_chain(
                        &exit_ref.dialer,
                        &engine_ref.tls_config,
                        &upstreams,
                        &exit_ref.preferred_upstream,
                        &q_vec,
                        attempt_timeout,
                        Some(&engine_ref.metrics),
                    )
                    .await;
                    match raw {
                        Ok(reply) => {
                            let done_ms = engine_ref.clock.now_ms();
                            if cacheable {
                                let ev = exit_ref.dns_cache.store(store_key, q_id, &reply, done_ms);
                                if ev > 0 {
                                    engine_ref
                                        .metrics
                                        .dns_cache_evictions
                                        .fetch_add(ev, Ordering::Relaxed);
                                }
                            }
                            if domain_fwd {
                                exit_ref.domain_table.observe(&reply, done_ms);
                            }
                            engine_ref.record_exit_success(&exit_ref, false);
                            Ok(reply)
                        }
                        Err(e) => {
                            engine_ref
                                .metrics
                                .dns_upstream_errors
                                .fetch_add(1, Ordering::Relaxed);
                            if let Some(fk) = failure_kind_from_error(&e) {
                                if matches!(
                                    fk,
                                    FailureKind::AuthFailed | FailureKind::TlsVerifyFailed
                                ) {
                                    if fk == FailureKind::TlsVerifyFailed {
                                        engine_ref
                                            .metrics
                                            .dial_tls_verify_failed
                                            .fetch_add(1, Ordering::Relaxed);
                                    }
                                    engine_ref.record_admitted_failure(
                                        &exit_ref,
                                        Some(round),
                                        fk,
                                        &e.to_string(),
                                    );
                                }
                            }
                            Err(e)
                        }
                    }
                })
                .await;

            if !coalesced {
                half_open_guard.upstream_tried();
            }
            if coalesced {
                self.metrics
                    .dns_singleflight_coalesced
                    .fetch_add(1, Ordering::Relaxed);
            } else if match &res {
                Ok(_) => true,
                Err(e) => matches!(
                    failure_kind_from_error(e),
                    Some(FailureKind::AuthFailed | FailureKind::TlsVerifyFailed)
                ),
            } {
                half_open_guard.disarm();
            }
            let reply = res?;
            if coalesced && target.domain_forward {
                target
                    .exit
                    .domain_table
                    .observe(&reply, self.clock.now_ms());
            }
            return Ok(if coalesced {
                restamp_reply_for_query(&reply, query, parsed)
            } else {
                reply
            });
        }

        // Non-cacheable query shape (e.g. non-standard EDNS options, multiple questions).
        self.metrics
            .dns_cache_misses
            .fetch_add(1, Ordering::Relaxed);
        half_open_guard.upstream_tried();
        let upstreams = target.exit.upstreams.load_full();
        let reply = resolve_upstream_chain(
            &target.exit.dialer,
            &self.tls_config,
            &upstreams,
            &target.exit.preferred_upstream,
            query,
            attempt_timeout,
            Some(&self.metrics),
        )
        .await
        .inspect_err(|e| {
            self.metrics
                .dns_upstream_errors
                .fetch_add(1, Ordering::Relaxed);
            if e.is_auth_failure() {
                self.record_admitted_failure(
                    &target.exit,
                    Some(round),
                    FailureKind::AuthFailed,
                    &e.to_string(),
                );
                half_open_guard.disarm();
            } else if e.is_tls_verify_failure() {
                self.metrics
                    .dial_tls_verify_failed
                    .fetch_add(1, Ordering::Relaxed);
                self.record_admitted_failure(
                    &target.exit,
                    Some(round),
                    FailureKind::TlsVerifyFailed,
                    &e.to_string(),
                );
                half_open_guard.disarm();
            }
        })?;
        // A sole exit counts consecutive failures, so every success has to be reported.
        if admission.acquired_half_open || target.exit.fsm.is_sole_exit() {
            self.record_exit_success(&target.exit, false);
            half_open_guard.disarm();
        }
        if target.domain_forward {
            target
                .exit
                .domain_table
                .observe(&reply, self.clock.now_ms());
        }
        Ok(reply)
    }

    fn spawn_dns_refresh(
        self: &Arc<Self>,
        exit: Arc<ExitState>,
        key: DnsCacheKey,
        query_id: u16,
        query: Vec<u8>,
        attempt_timeout: Duration,
        domain_forward: bool,
    ) -> bool {
        let Ok(permit) = self.dns_inflight_sem.clone().try_acquire_owned() else {
            return false;
        };
        if !exit.dns_cache.begin_refresh(&key) {
            drop(permit);
            return false;
        }
        let engine = Arc::clone(self);
        tokio::spawn(async move {
            let _permit = permit;
            let upstreams = exit.upstreams.load_full();
            let res = tokio::time::timeout(
                Duration::from_millis(DNS_REFRESH_TIMEOUT_MS),
                resolve_upstream_chain(
                    &exit.dialer,
                    &engine.tls_config,
                    &upstreams,
                    &exit.preferred_upstream,
                    &query,
                    attempt_timeout,
                    Some(&engine.metrics),
                ),
            )
            .await;
            match res {
                Ok(Ok(reply)) => {
                    let now_ms = engine.clock.now_ms();
                    let ev = exit.dns_cache.store(key.clone(), query_id, &reply, now_ms);
                    if ev > 0 {
                        engine
                            .metrics
                            .dns_cache_evictions
                            .fetch_add(ev, Ordering::Relaxed);
                    }
                    if domain_forward {
                        exit.domain_table.observe(&reply, now_ms);
                    }
                    // The stale hit that started this may hold a sole exit's retry slot.
                    if exit.fsm.is_sole_exit() {
                        engine.record_exit_success(&exit, false);
                    }
                }
                Ok(Err(e)) => {
                    warn!(exit_id = %exit.exit_id, qname = %key.name_lower, error = %e, "background DNS SWR refresh failed");
                }
                Err(_) => {
                    warn!(exit_id = %exit.exit_id, qname = %key.name_lower, "background DNS SWR refresh timed out");
                }
            }
            exit.dns_cache.end_refresh(&key);
        });
        true
    }

    pub fn health(&self) -> HealthPayload {
        let snap = self.snapshot();
        let now_ms = self.clock.now_ms();
        let fleet = self.fleet.status(now_ms, snap.active_exit_count());
        let status = if fleet.host_egress_suspect {
            "degraded_host_egress_suspect"
        } else if snap.restored_from_snapshot {
            "degraded_snapshot_offline"
        } else {
            "ok"
        };
        HealthPayload {
            ok: true,
            status,
            epoch: snap.config_epoch,
            rev: snap.route_rev,
            lease_epoch: snap.lease_epoch,
            routes: snap.cfg.routes.len(),
            exits: snap.exits.len(),
            active_conns: self.inflight.active(),
            restored_from_snapshot: snap.restored_from_snapshot,
            offline_renew_only: snap.cfg.offline_renew_only,
            fleet,
        }
    }

    pub fn stats(&self) -> StatsPayload {
        let snap = self.snapshot();
        let now_ms = self.clock.now_ms();
        let mut exits: Vec<ExitStats> = snap.exits.values().map(|e| e.stats()).collect();
        exits.sort_by(|a, b| a.exit_id.cmp(&b.exit_id));
        StatsPayload {
            epoch: snap.config_epoch,
            rev: snap.route_rev,
            lease_epoch: snap.lease_epoch,
            routes: snap.cfg.routes.len(),
            exits_count: exits.len(),
            dns_cache_global_entries: self.dns_cache_global_count.load(Ordering::Relaxed),
            dns_inflight_available: self.dns_inflight_sem.available_permits(),
            restored_from_snapshot: snap.restored_from_snapshot,
            fleet: self.fleet.status(now_ms, snap.active_exit_count()),
            buffer_pool: self.buffer_pool.stats(),
            metrics: self.metrics.snapshot(),
            exits,
        }
    }

    pub fn subscribe_events(&self, after: Option<&str>) -> Result<EventSubscription, ProxyError> {
        self.events.subscribe(after)
    }
}

pub fn failure_kind_from_error(err: &ProxyError) -> Option<FailureKind> {
    match err {
        ProxyError::AuthFailed(_) => Some(FailureKind::AuthFailed),
        ProxyError::TlsVerifyFailed(_) => Some(FailureKind::TlsVerifyFailed),
        ProxyError::DialTimeout(_) => Some(FailureKind::Timeout),
        ProxyError::DialTransport(_) => Some(FailureKind::Transport),
        ProxyError::UpstreamRejected(_) => Some(FailureKind::UpstreamRejected),
        ProxyError::Protocol(_) => Some(FailureKind::Protocol),
        _ => None,
    }
}

fn route_matches_selector(
    r: &Route,
    rem_ip: Option<IpAddr>,
    rem_key: Option<&str>,
    rem_entity: Option<&str>,
) -> bool {
    if let Some(ip) = rem_ip {
        if !r.vm_ip.trim().is_empty() && parse_unmapped_ip(&r.vm_ip).ok() == Some(ip) {
            return true;
        }
    }
    if let Some(k) = rem_key {
        if r.route_key.as_deref().map(str::trim) == Some(k) {
            return true;
        }
    }
    if let Some(eid) = rem_entity {
        if r.entity_id.as_deref().map(str::trim) == Some(eid) {
            return true;
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn build_snapshot(
    cfg: Config,
    old: Option<&RoutingSnapshot>,
    config_epoch: u64,
    route_rev: u64,
    lease_epoch: u64,
    restored_from_snapshot: bool,
    now_ms: u64,
    dns_cache_global_count: &Arc<AtomicUsize>,
) -> Result<(RoutingSnapshot, usize, Vec<PendingExitMutation>), ProxyError> {
    let upstreams = Arc::new(cfg.resolved_dns_upstreams());
    let default_bind_ip = match cfg
        .bind_source_ip
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(parse_unmapped_ip(raw)?),
        None => None,
    };
    let dial_timeout = cfg.dial_timeout();

    let has_routes = !cfg.routes.is_empty();
    if !has_routes && cfg.proxy_url.trim().is_empty() && !cfg.allow_empty_routes {
        return Err(ProxyError::InvalidConfig(
            "proxy_url is required when no routes are configured".to_owned(),
        ));
    }

    let mut exits: HashMap<CompactString, Arc<ExitState>> = HashMap::new();
    let mut exits_by_reuse_key: HashMap<ReuseKey, Arc<ExitState>> = HashMap::new();
    let mut pending_mutations: HashMap<ReuseKey, PendingExitMutation> = HashMap::new();
    let mut exit_url_check: HashMap<CompactString, CompactString> = HashMap::new();
    let mut preserved_ids: HashSet<CompactString> = HashSet::new();

    let mut get_or_build_exit = |explicit_id: Option<&str>,
                                 raw_url: &str,
                                 bind_ip: Option<IpAddr>,
                                 tls_probe: bool,
                                 manually_disabled: bool|
     -> Result<Arc<ExitState>, ProxyError> {
        let parsed = ParsedProxyUrl::parse(raw_url)?;
        let exit_id = explicit_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(CompactString::from)
            .unwrap_or_else(|| parsed.canonical_hash.clone());

        if let Some(prev_hash) = exit_url_check.get(&exit_id) {
            if *prev_hash != parsed.canonical_hash {
                return Err(ProxyError::InvalidConfig(format!(
                    "conflicting proxy_url for duplicate proxy_id {exit_id:?}"
                )));
            }
        } else {
            exit_url_check.insert(exit_id.clone(), parsed.canonical_hash.clone());
        }

        let reuse_key = ReuseKey {
            exit_id: exit_id.clone(),
            canonical_hash: parsed.canonical_hash.clone(),
            bind_source_ip: bind_ip,
            allow_loopback_targets: cfg.allow_loopback_targets,
        };

        if let Some(existing) = exits_by_reuse_key.get(&reuse_key) {
            if let Some(pm) = pending_mutations.get_mut(&reuse_key) {
                // Stage OR'd flags on reused live exit without touching it before commit.
                pm.tls_probe_required |= tls_probe;
                pm.manual_disable |= manually_disabled;
            } else {
                // Brand-new unexposed ExitState built during this snapshot only.
                if tls_probe {
                    existing.tls_probe_required.store(true, Ordering::Relaxed);
                }
                if manually_disabled {
                    existing.fsm.manual_disable(now_ms);
                }
            }
            return Ok(Arc::clone(existing));
        }

        if let Some(prev_snap) = old {
            if let Some(reused) = prev_snap.exits_by_reuse_key.get(&reuse_key) {
                let prev_up = reused.upstreams.load();
                let next_upstreams = (**prev_up != *upstreams).then(|| Arc::clone(&upstreams));
                pending_mutations.insert(
                    reuse_key.clone(),
                    PendingExitMutation {
                        exit: Arc::clone(reused),
                        upstreams: next_upstreams,
                        tls_probe_required: tls_probe,
                        fsm_cfg: cfg.fsm.clone(),
                        manual_disable: manually_disabled,
                    },
                );
                preserved_ids.insert(exit_id.clone());
                exits.insert(exit_id, Arc::clone(reused));
                exits_by_reuse_key.insert(reuse_key, Arc::clone(reused));
                return Ok(Arc::clone(reused));
            }
        }

        let dialer = ProxyDialer::from_parsed(
            parsed.clone(),
            dial_timeout,
            bind_ip,
            cfg.allow_loopback_targets,
        );
        let state = Arc::new(ExitState {
            exit_id: exit_id.clone(),
            canonical_key: parsed.canonical_hash,
            redacted_url: parsed.redacted_url,
            bind_source_ip: bind_ip,
            dialer,
            tls_probe_required: AtomicBool::new(tls_probe),
            upstreams: ArcSwap::from(Arc::clone(&upstreams)),
            preferred_upstream: AtomicUsize::new(0),
            dns_cache: Arc::new(DnsCache::new(
                cfg.dns_cache_per_exit,
                Arc::clone(dns_cache_global_count),
                cfg.dns_cache_global_max,
            )),
            dns_singleflight: Arc::new(DnsSingleflight::new()),
            domain_table: Arc::new(DomainTable::new(cfg.domain_forward_per_exit)),
            fsm: ExitFsm::new(now_ms, cfg.fsm.clone(), false, manually_disabled),
            conn_sem: Arc::new(Semaphore::new(cfg.max_conns_per_exit.max(1))),
            active_conns: AtomicUsize::new(0),
            total_conns: AtomicU64::new(0),
            bytes_tx: AtomicU64::new(0),
            bytes_rx: AtomicU64::new(0),
        });
        exits.insert(exit_id, Arc::clone(&state));
        exits_by_reuse_key.insert(reuse_key, Arc::clone(&state));
        Ok(state)
    };

    let mut by_ip: HashMap<IpAddr, Arc<RouteEntry>> = HashMap::with_capacity(cfg.routes.len());
    let mut by_key: HashMap<CompactString, Arc<RouteEntry>> = HashMap::new();
    let mut entity_sems: HashMap<CompactString, Arc<Semaphore>> = HashMap::new();
    let mut explicit_route_keys: HashSet<CompactString> = HashSet::new();
    let mut entity_id_counts: HashMap<CompactString, usize> = HashMap::new();

    for r in &cfg.routes {
        if let Some(eid) = r
            .entity_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            *entity_id_counts
                .entry(CompactString::from(eid))
                .or_insert(0) += 1;
        }
    }

    for r in &cfg.routes {
        let vm_ip = if r.vm_ip.trim().is_empty() {
            None
        } else {
            let ip = parse_unmapped_ip(&r.vm_ip)
                .map_err(|e| ProxyError::InvalidConfig(format!("route {:?}: {e}", r.vm_ip)))?;
            if by_ip.contains_key(&ip) {
                return Err(ProxyError::InvalidConfig(format!(
                    "route {ip}: duplicate vm_ip"
                )));
            }
            Some(ip)
        };
        let route_key = r
            .route_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(CompactString::from);
        let entity_id = r
            .entity_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(CompactString::from);
        if vm_ip.is_none() && route_key.is_none() && entity_id.is_none() {
            return Err(ProxyError::InvalidConfig(
                "route requires vm_ip, route_key, or entity_id".to_owned(),
            ));
        }
        if let Some(ref rk) = route_key {
            if !explicit_route_keys.insert(rk.clone()) {
                return Err(ProxyError::InvalidConfig(format!(
                    "duplicate route_key {rk:?}"
                )));
            }
        }
        if r.proxy_url.trim().is_empty() {
            return Err(ProxyError::InvalidConfig(format!(
                "route {:?}: proxy_url is required",
                vm_ip
                    .map(|i| i.to_string())
                    .or_else(|| route_key.as_ref().map(|k| k.to_string()))
            )));
        }
        let bind_ip = match r
            .bind_source_ip
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Some(parse_unmapped_ip(raw)?),
            None => default_bind_ip,
        };
        let exit = get_or_build_exit(
            r.proxy_id.as_deref(),
            &r.proxy_url,
            bind_ip,
            r.tls_probe_required || cfg.tls_probe_required,
            r.manually_disabled,
        )?;

        let entity_sem = match &entity_id {
            Some(eid) => Arc::clone(
                entity_sems
                    .entry(eid.clone())
                    .or_insert_with(|| Arc::new(Semaphore::new(cfg.max_conns_per_entity.max(1)))),
            ),
            None => Arc::new(Semaphore::new(cfg.max_conns_per_entity.max(1))),
        };

        let entry = Arc::new(RouteEntry {
            vm_ip,
            route_key: route_key.clone(),
            entity_id: entity_id.clone(),
            entity_kind: r.entity_kind.clone(),
            tenant_id: r
                .tenant_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(CompactString::from),
            pin_mode: r.pin_mode,
            lease_epoch: r.lease_epoch,
            policy_blocked: r.policy_blocked,
            domain_forward: r.domain_forward,
            dns_empty_types: r.dns_empty_types.clone().map(Arc::new),
            explicit_password: r
                .explicit_password
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            exit,
            entity_sem,
        });

        if let Some(ip) = vm_ip {
            by_ip.insert(ip, Arc::clone(&entry));
        }
        if let Some(rk) = route_key {
            by_key.insert(rk, Arc::clone(&entry));
        }
        if let Some(eid) = entity_id {
            if entity_id_counts.get(&eid).copied() == Some(1) && !by_key.contains_key(&eid) {
                by_key.insert(eid, Arc::clone(&entry));
            }
        }
    }

    // Fail-closed structural rule: default_exit is ONLY created when `routes` is empty.
    let default_exit = if !has_routes && !cfg.proxy_url.trim().is_empty() {
        let explicit = if cfg.proxy_id.trim().is_empty() {
            Some("default")
        } else {
            Some(cfg.proxy_id.as_str())
        };
        Some(get_or_build_exit(
            explicit,
            &cfg.proxy_url,
            default_bind_ip,
            cfg.tls_probe_required,
            cfg.manually_disabled,
        )?)
    } else {
        // Still validate proxy_url if supplied alongside routes so malformed configs never slip through.
        if !cfg.proxy_url.trim().is_empty() {
            let _ = ParsedProxyUrl::parse(&cfg.proxy_url)?;
        }
        None
    };

    let dns_empty_types = cfg.dns_empty_types.clone();
    let domain_forward = cfg.domain_forward;
    let dns_cache_disabled = cfg.dns_cache_disabled;
    let preserved_count = preserved_ids.len();

    let active_initial = exits.values().filter(|e| e.fsm.is_active()).count();
    Ok((
        RoutingSnapshot {
            cfg,
            config_epoch,
            route_rev,
            lease_epoch,
            default_exit,
            by_ip,
            by_key,
            exits,
            exits_by_reuse_key,
            upstreams,
            dns_empty_types,
            domain_forward,
            dns_cache_disabled,
            has_routes,
            restored_from_snapshot,
            active_exits: AtomicUsize::new(active_initial),
        },
        preserved_count,
        pending_mutations.into_values().collect(),
    ))
}

struct PendingExitMutation {
    exit: Arc<ExitState>,
    upstreams: Option<Arc<Vec<String>>>,
    tls_probe_required: bool,
    fsm_cfg: FsmConfig,
    manual_disable: bool,
}

fn commit_pending_exit_mutations(mutations: Vec<PendingExitMutation>, now_ms: u64) {
    for m in mutations {
        if let Some(up) = m.upstreams {
            m.exit.upstreams.store(up);
            m.exit.preferred_upstream.store(0, Ordering::Relaxed);
        }
        m.exit
            .tls_probe_required
            .store(m.tls_probe_required, Ordering::Relaxed);
        m.exit.fsm.update_config(m.fsm_cfg);
        if m.manual_disable {
            m.exit.fsm.manual_disable(now_ms);
        }
    }
}

/// RAII guard ensuring a single-flight `HALF_OPEN` trial ticket is always released
/// if the caller exits early (e.g. cache hit, cancellation, capacity error, ambiguous domain).
pub struct HalfOpenGuard<'a> {
    exit: &'a ExitState,
    armed: bool,
}

impl<'a> HalfOpenGuard<'a> {
    pub fn new(exit: &'a ExitState, acquired_half_open: bool) -> Self {
        Self {
            exit,
            armed: acquired_half_open,
        }
    }

    pub fn disarm(&mut self) {
        self.armed = false;
    }

    /// The attempt went upstream. On a sole exit the retry slot is then spent even if no
    /// result gets recorded (DNS does not record transport failures).
    fn upstream_tried(&mut self) {
        if self.exit.fsm.is_sole_exit() {
            self.armed = false;
        }
    }
}

impl Drop for HalfOpenGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.exit.fsm.release_half_open_ticket();
        }
    }
}

/// Owned variant of `HalfOpenGuard` that can be constructed synchronously upon ticket
/// acquisition, held across `.await` points, and moved into a spawned `async move` task
/// so cancellation before first poll still releases `half_open_probe_in_flight`.
pub struct OwnedHalfOpenGuard {
    exit: Arc<ExitState>,
    armed: bool,
}

impl OwnedHalfOpenGuard {
    pub fn new(exit: Arc<ExitState>, acquired_half_open: bool) -> Self {
        Self {
            exit,
            armed: acquired_half_open,
        }
    }

    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for OwnedHalfOpenGuard {
    fn drop(&mut self) {
        if self.armed {
            self.exit.fsm.release_half_open_ticket();
        }
    }
}
