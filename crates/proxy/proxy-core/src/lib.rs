//! `proxy-core` — high-density, self-healing, multi-entity Rust proxy engine
//! (drop-in replacement for Go `worker/cmd/kin-egress`, designed for >5,000 accounts).

pub mod client_host;
pub mod clock;
pub mod config;
pub mod dialer;
pub mod dns;
pub mod error;
pub mod events;
pub mod explicit;
pub mod fsm;
pub mod oauth_block;
pub mod probe;
pub mod relay;
pub mod router;
pub mod server;
pub mod snapshot;
pub mod socket_opts;

pub use client_host::{
    AMBIGUOUS_PEEK_MAX_BYTES, AMBIGUOUS_PEEK_TIMEOUT, ClientHostProbe, extract_client_host,
    peek_client_host, validate_forward_host,
};
pub use clock::{Clock, ManualClock, SystemClock};
pub use config::{
    Config, DEFAULT_DNS_UPSTREAMS, EntityKind, FsmConfig, PinMode, ProbeConfig, Route,
    constant_time_eq, redact_proxy_url,
};
pub use dialer::{MAX_CONNECT_HEAD_BYTES, ProxyDialer, TunnelStream, build_tls_client_config};
pub use dns::{
    DNS_RCODE_FORMERR, DNS_RCODE_NOERROR, DNS_RCODE_NXDOMAIN, DNS_RCODE_SERVFAIL, DNS_TYPE_A,
    DNS_TYPE_AAAA, DNS_TYPE_CNAME, DNS_TYPE_OPT, DNS_TYPE_SOA, DnsCache, DnsSingleflight,
    DomainRewrite, DomainTable, truncate_dns_udp, udp_max_payload_size,
};
pub use error::ProxyError;
pub use events::{
    EventRingBuffer, EventSubscription, MetricsSnapshot, ProxyEvent, ProxyEventKind, ProxyMetrics,
};
pub use fsm::{
    AdmissionPermit, ExitFsm, ExitHealthState, FailureKind, FleetCircuitBreaker, FleetStatus,
    ProbeEligibility,
};
pub use oauth_block::{OAUTH_BLOCK_BANNER, is_oauth_block_dest, sniff_oauth_block};
pub use probe::{ProbeRequest, ProbeSummary, run_probe_pass, spawn_background_prober};
pub use relay::{BufferPool, InflightGuard, InflightTracker, relay_tcp_bidirectional};
pub use router::{
    EngineOptions, ExitState, ExitStats, HealthPayload, ProxyEngine, ReloadReceipt,
    RouteDeltaRequest, RouteRemoveSelector, RoutingSnapshot, StatsPayload,
};
pub use server::{BoundAddrs, RunningDataPlane, forward_tcp_direct, start_data_plane};
pub use snapshot::{
    RouteSnapshotFile, SNAPSHOT_SCHEMA_VERSION, load_snapshot, write_snapshot_atomic,
};

/// Machine-readable capability list emitted by `kin-proxy --print-capabilities`
/// and `GET /internal/v1/proxy/capabilities`.
pub fn capabilities_json() -> serde_json::Value {
    serde_json::json!({
        "name": "kin-proxy",
        "version": env!("CARGO_PKG_VERSION"),
        "protocol_version": 1,
        "capabilities": [
            "egress_json_v1_compat",
            "transparent_v4_origdst",
            "transparent_v6_origdst",
            "explicit_socks5",
            "explicit_http_connect",
            "socks5_upstream",
            "http_connect_buffered_16k",
            "retry_zero_after_write",
            "retry_zero_on_auth_fail",
            "ip_bind_address_no_port",
            "tcp_keepalive_15_15_3",
            "oauth_kin_block",
            "pooled_readiness_relay",
            "exit_state_dedup",
            "arcswap_incremental_reload",
            "per_exit_lru_dns",
            "dns_cold_singleflight",
            "dns_empty_types",
            "doh_rustls_and_tcp_fallback",
            "per_exit_domain_forward",
            "fsm_6state",
            "manually_disabled_no_auto_resurrect",
            "fleet_circuit_breaker",
            "boot_grace_timeout_only",
            "tiered_tls_probe",
            "snapshot_0600_atomic",
            "offline_renew_only",
            "uds_control_v1",
            "delta_routes_fenced",
            "event_ring_epoch_seq",
            "sighup_reload",
            "graceful_inflight_drain"
        ]
    })
}
