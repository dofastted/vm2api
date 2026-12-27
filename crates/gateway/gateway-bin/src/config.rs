use gateway_store::{
    DEFAULT_PG_CONNECT_TIMEOUT_MS, DEFAULT_PG_POOL_MAX, DEFAULT_REDIS_COMMAND_TIMEOUT_MS,
    DEFAULT_REDIS_CONNECT_TIMEOUT_MS, DEFAULT_REDIS_KEY_PREFIX, DbBackend, StoreConfig, StoreError,
    resolve_db_driver_from_env, resolve_pg_connect_timeout_ms_from_env,
    resolve_pg_database_url_from_env, resolve_pg_pool_max_from_env,
    resolve_redis_command_timeout_ms_from_env, resolve_redis_connect_timeout_ms_from_env,
    resolve_redis_key_prefix_from_env, resolve_redis_state_url_from_env,
    resolve_redis_url_from_env,
};
use scheduler_proto::NodeType;
use std::fs;
use std::path::PathBuf;

pub const MIN_WORKER_THREADS: usize = 1;
pub const MAX_WORKER_THREADS: usize = 256;
pub const DEFAULT_MAX_BODY_CEILING_BYTES: usize = 128 * 1024 * 1024;
pub const DEFAULT_MAX_REQUEST_BYTES: usize = 32 * 1024 * 1024;
/// `KIN_SCHEDULER_LEASE_TTL_MS` default.
pub const DEFAULT_SCHEDULER_LEASE_TTL_MS: u64 = 120_000;
/// `KIN_SCHEDULER_CONFIG_BARRIER_TIMEOUT_MS` default (`EngineOptions::default()`).
pub const DEFAULT_SCHEDULER_CONFIG_BARRIER_TIMEOUT_MS: u64 = 2_000;
/// `KIN_SCHEDULER_REAP_INTERVAL_MS` default.
pub const DEFAULT_SCHEDULER_REAP_INTERVAL_MS: u64 = 5_000;

/// A positive integer env var, else `default` (unset, empty, `0` or garbage).
fn positive_u64_env(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(default)
}

/// `dataplane_mode` in the gateway stats and listen log. Every platform is on Rust.
pub const DATAPLANE_MODE: &str = "all";

/// Node types whose live telemetry the Rust dataplane owns in the scheduler.
pub const DATAPLANE_NODE_TYPES: [NodeType; 4] = [
    NodeType::ClaudeVm,
    NodeType::CodexVm,
    NodeType::GeminiEnv,
    NodeType::ApiEndpoint,
];

pub fn default_host_worker_threads() -> usize {
    std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4)
        .clamp(MIN_WORKER_THREADS, MAX_WORKER_THREADS)
}

pub fn resolve_worker_threads_from_raw(raw: Option<&str>, host_cores: usize) -> usize {
    let fallback = host_cores.clamp(MIN_WORKER_THREADS, MAX_WORKER_THREADS);
    raw.and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .map(|n| n.clamp(MIN_WORKER_THREADS, MAX_WORKER_THREADS))
        .unwrap_or(fallback)
}

#[derive(Clone, Debug)]
pub struct GatewayConfig {
    pub project_root: PathBuf,
    pub data_dir: PathBuf,
    pub listen_host: String,
    pub listen_port: u16,
    pub scheduler_token_file: PathBuf,
    pub internal_token: String,
    pub db_driver: DbBackend,
    pub database_url: Option<String>,
    pub redis_url: Option<String>,
    pub redis_state_url: Option<String>,
    pub pg_pool_max: usize,
    pub pg_connect_timeout_ms: u64,
    pub redis_key_prefix: String,
    pub redis_command_timeout_ms: u64,
    pub redis_connect_timeout_ms: u64,
    pub worker_threads: usize,
    pub routing_file: PathBuf,
    pub bootstrap_lock_fd: Option<i32>,
    pub shutdown_drain_timeout_ms: u64,
    pub bluegreen_enabled: bool,
    pub standby_start: bool,
    pub rate_capacity: f64,
    pub rate_refill_per_sec: f64,
    pub rate_capacity_explicit: bool,
    pub max_body_bytes: usize,
    /// `EngineOptions.lease_ttl_ms` (`KIN_SCHEDULER_LEASE_TTL_MS`).
    pub scheduler_lease_ttl_ms: u64,
    /// `EngineOptions.config_barrier_timeout_ms` (`KIN_SCHEDULER_CONFIG_BARRIER_TIMEOUT_MS`).
    pub scheduler_config_barrier_timeout_ms: u64,
    /// Embedded scheduler lease reaper period (`KIN_SCHEDULER_REAP_INTERVAL_MS`).
    pub scheduler_reap_interval_ms: u64,
    /// `EngineOptions.reserved_headroom_pct` (`KIN_POOL_RESERVED_HEADROOM_PCT`, `0..=90`).
    pub pool_reserved_headroom_pct: u8,
    /// `EngineOptions.reserved_headroom_yield_keys` (`KIN_POOL_RESERVED_HEADROOM_YIELD_KEYS`).
    pub pool_reserved_headroom_yield_keys: Vec<compact_str::CompactString>,
    /// The embedding caller pushes the scheduler topology itself, so no Rust topology controller
    /// runs. Never set from the environment; the gateway binary always leaves it `false`.
    pub external_topology: bool,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        let project_root = PathBuf::from(".");
        let data_dir = project_root.join("data");
        let run_dir = data_dir.join("run");
        Self {
            routing_file: resolve_project_config_file(&project_root, "routing.json"),
            project_root,
            data_dir,
            listen_host: "0.0.0.0".to_owned(),
            listen_port: 8787,
            scheduler_token_file: run_dir.join("scheduler.token"),
            internal_token: generate_ephemeral_token(),
            db_driver: DbBackend::Postgres,
            database_url: None,
            redis_url: None,
            redis_state_url: None,
            pg_pool_max: DEFAULT_PG_POOL_MAX,
            pg_connect_timeout_ms: DEFAULT_PG_CONNECT_TIMEOUT_MS,
            redis_key_prefix: DEFAULT_REDIS_KEY_PREFIX.to_owned(),
            redis_command_timeout_ms: DEFAULT_REDIS_COMMAND_TIMEOUT_MS,
            redis_connect_timeout_ms: DEFAULT_REDIS_CONNECT_TIMEOUT_MS,
            worker_threads: default_host_worker_threads(),
            bootstrap_lock_fd: None,
            shutdown_drain_timeout_ms: 30_000,
            bluegreen_enabled: false,
            standby_start: false,
            rate_capacity: 60.0,
            rate_refill_per_sec: 1.0,
            rate_capacity_explicit: false,
            max_body_bytes: DEFAULT_MAX_BODY_CEILING_BYTES,
            scheduler_lease_ttl_ms: DEFAULT_SCHEDULER_LEASE_TTL_MS,
            scheduler_config_barrier_timeout_ms: DEFAULT_SCHEDULER_CONFIG_BARRIER_TIMEOUT_MS,
            scheduler_reap_interval_ms: DEFAULT_SCHEDULER_REAP_INTERVAL_MS,
            pool_reserved_headroom_pct: 0,
            pool_reserved_headroom_yield_keys: Vec::new(),
            external_topology: false,
        }
    }
}

impl GatewayConfig {
    // The two host-network colors have distinct listen ports, even on installations
    // predating KIN_BG_COLOR. A kernel child dies with its own container.
    pub(crate) fn codex_run_dir(&self) -> Option<PathBuf> {
        self.bluegreen_enabled.then(|| {
            self.project_root
                .join("vms/run")
                .join(format!("bg-{}", self.listen_port))
        })
    }

    /// `EngineOptions` from `KIN_SCHEDULER_*` / `KIN_POOL_RESERVED_HEADROOM_*`.
    pub fn engine_options(&self) -> scheduler_core::EngineOptions {
        scheduler_core::EngineOptions {
            lease_ttl_ms: self.scheduler_lease_ttl_ms,
            config_barrier_timeout_ms: self.scheduler_config_barrier_timeout_ms,
            reserved_headroom_pct: self.pool_reserved_headroom_pct,
            reserved_headroom_yield_keys: self.pool_reserved_headroom_yield_keys.clone(),
        }
    }
    pub fn from_env() -> Result<Self, StoreError> {
        let project_root = std::env::var("KIN_PROJECT_ROOT")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let data_dir = std::env::var("KIN_DATA_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| project_root.join("data"));
        let run_dir = data_dir.join("run");

        let listen_host = std::env::var("HOST").unwrap_or_else(|_| "0.0.0.0".to_owned());
        let listen_port = std::env::var("PORT")
            .ok()
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(8787);

        let scheduler_token_file = std::env::var("KIN_SCHEDULER_TOKEN_FILE")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| run_dir.join("scheduler.token"));

        let internal_token = std::env::var("KIN_SCHEDULER_TOKEN")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .or_else(|| {
                fs::read_to_string(&scheduler_token_file)
                    .ok()
                    .map(|v| v.trim().to_owned())
                    .filter(|v| !v.is_empty())
            })
            .unwrap_or_else(generate_ephemeral_token);

        let database_url = resolve_pg_database_url_from_env();
        let redis_url = resolve_redis_url_from_env();
        let redis_state_url = resolve_redis_state_url_from_env();
        let db_driver = resolve_db_driver_from_env()?;
        let pg_pool_max = resolve_pg_pool_max_from_env();
        let pg_connect_timeout_ms = resolve_pg_connect_timeout_ms_from_env();
        let redis_key_prefix = resolve_redis_key_prefix_from_env();
        let redis_command_timeout_ms = resolve_redis_command_timeout_ms_from_env();
        let redis_connect_timeout_ms = resolve_redis_connect_timeout_ms_from_env();
        let worker_threads = resolve_worker_threads_from_raw(
            std::env::var("KIN_TOKIO_WORKER_THREADS").ok().as_deref(),
            default_host_worker_threads(),
        );

        let routing_file = std::env::var("KIN_ROUTING_FILE")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| resolve_project_config_file(&project_root, "routing.json"));

        let bootstrap_lock_fd = std::env::var("VM2API_BOOTSTRAP_LOCK_FD")
            .ok()
            .and_then(|v| v.parse::<i32>().ok());
        let shutdown_drain_timeout_ms = std::env::var("KIN_SHUTDOWN_DRAIN_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(30_000);

        let bluegreen_enabled = std::env::var("KIN_STANDBY").ok().as_deref() == Some("1");
        let active_marker_present = std::env::var("KIN_STANDBY_ACTIVE_FILE")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .is_some_and(|p| PathBuf::from(p).exists());
        let standby_start = bluegreen_enabled && !active_marker_present;
        let (rate_capacity, rate_refill_per_sec, rate_capacity_explicit) = parse_rate_limit_env(
            std::env::var("KIN_RATE_CAP").ok().as_deref(),
            std::env::var("KIN_RATE_REFILL").ok().as_deref(),
        );
        let max_body_bytes = parse_max_body_env(std::env::var("KIN_MAX_BODY").ok().as_deref());
        let scheduler_lease_ttl_ms =
            positive_u64_env("KIN_SCHEDULER_LEASE_TTL_MS", DEFAULT_SCHEDULER_LEASE_TTL_MS);
        let scheduler_config_barrier_timeout_ms = positive_u64_env(
            "KIN_SCHEDULER_CONFIG_BARRIER_TIMEOUT_MS",
            DEFAULT_SCHEDULER_CONFIG_BARRIER_TIMEOUT_MS,
        );
        let scheduler_reap_interval_ms = positive_u64_env(
            "KIN_SCHEDULER_REAP_INTERVAL_MS",
            DEFAULT_SCHEDULER_REAP_INTERVAL_MS,
        );
        let pool_reserved_headroom_pct = std::env::var("KIN_POOL_RESERVED_HEADROOM_PCT")
            .ok()
            .and_then(|v| v.trim().parse::<u8>().ok())
            .unwrap_or(0)
            .min(90);
        let pool_reserved_headroom_yield_keys =
            std::env::var("KIN_POOL_RESERVED_HEADROOM_YIELD_KEYS")
                .ok()
                .map(|raw| {
                    raw.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(compact_str::CompactString::from)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();

        Ok(Self {
            project_root,
            data_dir,
            listen_host,
            listen_port,
            scheduler_token_file,
            internal_token,
            db_driver,
            database_url,
            redis_url,
            redis_state_url,
            pg_pool_max,
            pg_connect_timeout_ms,
            redis_key_prefix,
            redis_command_timeout_ms,
            redis_connect_timeout_ms,
            worker_threads,
            routing_file,
            bootstrap_lock_fd,
            shutdown_drain_timeout_ms,
            bluegreen_enabled,
            standby_start,
            rate_capacity,
            rate_refill_per_sec,
            rate_capacity_explicit,
            max_body_bytes,
            scheduler_lease_ttl_ms,
            scheduler_config_barrier_timeout_ms,
            scheduler_reap_interval_ms,
            pool_reserved_headroom_pct,
            pool_reserved_headroom_yield_keys,
            external_topology: false,
        })
    }

    pub fn to_store_config(&self) -> StoreConfig {
        StoreConfig {
            project_root: self.project_root.clone(),
            data_dir: self.data_dir.clone(),
            db_driver: self.db_driver,
            database_url: self.database_url.clone(),
            redis_url: self.redis_url.clone(),
            redis_state_url: self.redis_state_url.clone(),
            routing_file: self.routing_file.clone(),
            pg_pool_max: self.pg_pool_max,
            pg_connect_timeout_ms: self.pg_connect_timeout_ms,
            redis_key_prefix: self.redis_key_prefix.clone(),
            redis_command_timeout_ms: self.redis_command_timeout_ms,
            redis_connect_timeout_ms: self.redis_connect_timeout_ms,
        }
    }
}

/// Resolve a project config file preferring `<project_root>/config/<file_name>`,
/// falling back to the legacy `<project_root>/src/config/<file_name>` layout only
/// when the root file does not exist and the legacy file does (preserves compatibility
/// with legacy host bind mounts without introducing directory symlinks).
pub fn resolve_project_config_file(project_root: &std::path::Path, file_name: &str) -> PathBuf {
    let primary = project_root.join("config").join(file_name);
    if primary.exists() {
        return primary;
    }
    let legacy = project_root.join("src").join("config").join(file_name);
    if legacy.exists() {
        return legacy;
    }
    primary
}

/// Parse `KIN_RATE_CAP` / `KIN_RATE_REFILL` matching `src/lib/core/config.mjs:255-257`.
pub fn parse_rate_limit_env(cap_raw: Option<&str>, refill_raw: Option<&str>) -> (f64, f64, bool) {
    let cap_trimmed = cap_raw.map(str::trim).filter(|s| !s.is_empty());
    let rate_capacity_explicit = cap_trimmed.is_some();
    let rate_capacity = cap_trimmed
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(60.0);
    let rate_refill_per_sec = refill_raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(1.0);
    (rate_capacity, rate_refill_per_sec, rate_capacity_explicit)
}

/// Parse `KIN_MAX_BODY` ceiling matching `src/lib/core/config.mjs:248`.
pub fn parse_max_body_env(raw: Option<&str>) -> usize {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_MAX_BODY_CEILING_BYTES)
}

/// Resolve inbound request body limit from `routing.failover.max_request_mib` (`8..=128` MiB,
/// default `32` MiB), capped by the process ceiling (`KIN_MAX_BODY`, default `128` MiB),
/// matching `src/lib/core/config.mjs:69-91` (`maxRequestBytes` / `inboundBodyLimit`).
pub fn resolve_inbound_body_limit_bytes(
    routing: &serde_json::Value,
    ceiling_bytes: usize,
) -> usize {
    vm2_core::config::inbound_body_limit(Some(routing), ceiling_bytes as f64) as usize
}

fn generate_ephemeral_token() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    format!("gw_{pid:08x}_{nanos:032x}")
}
