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
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

pub const MIN_WORKER_THREADS: usize = 1;
pub const MAX_WORKER_THREADS: usize = 256;
pub const DEFAULT_MAX_BODY_CEILING_BYTES: usize = 128 * 1024 * 1024;
pub const DEFAULT_MAX_REQUEST_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_REQUEST_MIB_MIN: u64 = 8;
pub const MAX_REQUEST_MIB_MAX: u64 = 128;
/// `KIN_SCHEDULER_LEASE_TTL_MS` default (same as `scheduler-daemon`).
pub const DEFAULT_SCHEDULER_LEASE_TTL_MS: u64 = 120_000;
/// `KIN_SCHEDULER_CONFIG_BARRIER_TIMEOUT_MS` default (`EngineOptions::default()`).
pub const DEFAULT_SCHEDULER_CONFIG_BARRIER_TIMEOUT_MS: u64 = 2_000;
/// `KIN_SCHEDULER_REAP_INTERVAL_MS` default (same as `scheduler-daemon`).
pub const DEFAULT_SCHEDULER_REAP_INTERVAL_MS: u64 = 5_000;

/// Who compiles and pushes the scheduler topology (`ConfigSnapshot`), the 2s control-plane
/// telemetry and owns the `scheduler_*` persistence (`KIN_SCHEDULER_TOPOLOGY_OWNER`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TopologyOwner {
    /// Hosted Node `SchedulerRuntime` bootstraps / syncs the engine (legacy, opt-in via
    /// `KIN_SCHEDULER_TOPOLOGY_OWNER=node`).
    Node,
    /// `kin-gateway` builds the snapshot with `vm2-schedcfg` and Node backs off (default).
    #[default]
    Rust,
}

impl TopologyOwner {
    /// Only an explicit `node` falls back to the legacy Node owner; unset, blank or anything else
    /// is `rust`.
    pub fn parse_env(raw: Option<&str>) -> Self {
        match raw.unwrap_or("").trim().to_ascii_lowercase().as_str() {
            "node" => Self::Node,
            _ => Self::Rust,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Node => "node",
            Self::Rust => "rust",
        }
    }
}

/// A positive integer env var, else `default` (unset, empty, `0` or garbage).
fn positive_u64_env(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(default)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataplaneMode {
    #[default]
    Off,
    Anthropic,
    All,
}

impl DataplaneMode {
    pub fn parse_env(raw: Option<&str>) -> Self {
        match raw.unwrap_or("").trim().to_ascii_lowercase().as_str() {
            "anthropic" => Self::Anthropic,
            "all" | "*" => Self::All,
            _ => Self::Off,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Anthropic => "anthropic",
            Self::All => "all",
        }
    }
}

/// Resolve `KIN_RUST_DATAPLANE_MODE` + `KIN_RUST_DATAPLANE_PLATFORMS` into the effective mode and
/// per-platform switches. Both unset/blank means the default: every platform on Rust (`all`). An
/// explicit value always wins, including `off` / `none` (which never falls back to `all`).
pub fn resolve_dataplane(
    mode_raw: Option<&str>,
    platforms_raw: Option<&str>,
) -> (DataplaneMode, DataplanePlatforms) {
    let is_blank = |v: Option<&str>| v.is_none_or(|s| s.trim().is_empty());
    if is_blank(mode_raw) && is_blank(platforms_raw) {
        return (DataplaneMode::All, DataplanePlatforms::all());
    }
    let mut mode = DataplaneMode::parse_env(mode_raw);
    let platforms = DataplanePlatforms::parse_env(platforms_raw, mode);
    if mode == DataplaneMode::Off && platforms.any_enabled() {
        mode = if platforms == DataplanePlatforms::all() {
            DataplaneMode::All
        } else {
            DataplaneMode::Anthropic
        };
    }
    (mode, platforms)
}

/// Per-platform Rust dataplane cutover switches (`KIN_RUST_DATAPLANE_PLATFORMS`).
/// `Default` is all `false`; the process default (both env vars unset) is `all`, see
/// [`resolve_dataplane`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DataplanePlatforms {
    pub anthropic: bool,
    pub codex: bool,
    pub gemini: bool,
    pub api: bool,
}

impl DataplanePlatforms {
    pub const fn off() -> Self {
        Self {
            anthropic: false,
            codex: false,
            gemini: false,
            api: false,
        }
    }

    pub const fn all() -> Self {
        Self {
            anthropic: true,
            codex: true,
            gemini: true,
            api: true,
        }
    }

    pub const fn anthropic_default() -> Self {
        Self {
            anthropic: true,
            codex: false,
            gemini: false,
            api: true,
        }
    }

    pub fn from_mode(mode: DataplaneMode) -> Self {
        match mode {
            DataplaneMode::Off => Self::off(),
            DataplaneMode::Anthropic => Self::anthropic_default(),
            DataplaneMode::All => Self::all(),
        }
    }

    pub fn parse_env(platforms_raw: Option<&str>, fallback_mode: DataplaneMode) -> Self {
        let Some(trimmed) = platforms_raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Self::from_mode(fallback_mode);
        };
        let lower = trimmed.to_ascii_lowercase();
        if matches!(lower.as_str(), "off" | "none" | "0" | "false") {
            return Self::off();
        }
        if matches!(lower.as_str(), "all" | "*") {
            return Self::all();
        }

        let mut out = Self::off();
        for tok in lower.split(',') {
            match tok.trim() {
                "all" | "*" => return Self::all(),
                "anthropic" | "claude" | "cc" => out.anthropic = true,
                "codex" | "openai" => out.codex = true,
                "gemini" | "google" => out.gemini = true,
                "api" | "api_direct" | "direct" => out.api = true,
                _ => {}
            }
        }
        out
    }

    pub fn any_enabled(&self) -> bool {
        self.anthropic || self.codex || self.gemini || self.api
    }

    pub fn all_enabled(&self) -> bool {
        self.anthropic && self.codex && self.gemini && self.api
    }

    pub fn is_node_type_enabled(&self, node_type: NodeType) -> bool {
        match node_type {
            NodeType::ClaudeVm => self.anthropic,
            NodeType::CodexVm => self.codex,
            NodeType::GeminiEnv => self.gemini,
            NodeType::ApiEndpoint => self.api,
        }
    }

    pub fn owned_node_types(&self) -> Vec<NodeType> {
        let mut out = Vec::with_capacity(4);
        if self.anthropic {
            out.push(NodeType::ClaudeVm);
        }
        if self.codex {
            out.push(NodeType::CodexVm);
        }
        if self.gemini {
            out.push(NodeType::GeminiEnv);
        }
        if self.api {
            out.push(NodeType::ApiEndpoint);
        }
        out
    }
}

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

/// Resolve a filesystem path override from a raw env value: a non-blank value wins
/// verbatim (same blank handling as `KIN_ROUTING_FILE`), otherwise `default()` is used.
pub fn resolve_path_override_from_raw(
    raw: Option<&str>,
    default: impl FnOnce() -> PathBuf,
) -> PathBuf {
    raw.filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(default)
}

#[derive(Clone, Debug)]
pub struct GatewayConfig {
    pub project_root: PathBuf,
    pub data_dir: PathBuf,
    pub listen_host: String,
    pub listen_port: u16,
    pub node_host: String,
    pub node_port: u16,
    pub node_bin: String,
    pub node_script: PathBuf,
    pub manage_node: bool,
    pub scheduler_socket: PathBuf,
    pub scheduler_cap_file: PathBuf,
    pub scheduler_token_file: PathBuf,
    pub internal_token: String,
    pub dataplane_mode: DataplaneMode,
    pub dataplane_platforms: DataplanePlatforms,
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
    pub crag_protocol_spec_path: Option<PathBuf>,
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
    /// `KIN_SCHEDULER_TOPOLOGY_OWNER` (`node` | `rust`, default `rust`). Forced to `rust` when no
    /// route needs the Node child (see [`GatewayConfig::enforce_zero_node_topology`]).
    pub topology_owner: TopologyOwner,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        let project_root = PathBuf::from(".");
        let data_dir = project_root.join("data");
        let run_dir = data_dir.join("run");
        Self {
            node_script: project_root.join("src").join("server.mjs"),
            routing_file: resolve_project_config_file(&project_root, "routing.json"),
            project_root,
            data_dir,
            listen_host: "0.0.0.0".to_owned(),
            listen_port: 8787,
            node_host: "127.0.0.1".to_owned(),
            node_port: 8788,
            node_bin: "node".to_owned(),
            manage_node: true,
            scheduler_socket: run_dir.join("scheduler.sock"),
            scheduler_cap_file: run_dir.join("scheduler.cap.json"),
            scheduler_token_file: run_dir.join("scheduler.token"),
            internal_token: generate_ephemeral_token(),
            dataplane_mode: DataplaneMode::Off,
            dataplane_platforms: DataplanePlatforms::off(),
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
            crag_protocol_spec_path: None,
            rate_capacity: 60.0,
            rate_refill_per_sec: 1.0,
            rate_capacity_explicit: false,
            max_body_bytes: DEFAULT_MAX_BODY_CEILING_BYTES,
            scheduler_lease_ttl_ms: DEFAULT_SCHEDULER_LEASE_TTL_MS,
            scheduler_config_barrier_timeout_ms: DEFAULT_SCHEDULER_CONFIG_BARRIER_TIMEOUT_MS,
            scheduler_reap_interval_ms: DEFAULT_SCHEDULER_REAP_INTERVAL_MS,
            topology_owner: TopologyOwner::Rust,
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

    /// Zero-Node invariant: with no hosted Node child (`!needs_node`) nothing else can own the
    /// scheduler topology, so it is locked to `rust`. Returns `true` when a `node` owner was
    /// overridden (the caller logs it).
    pub fn enforce_zero_node_topology(&mut self, needs_node: bool) -> bool {
        if needs_node || self.topology_owner == TopologyOwner::Rust {
            return false;
        }
        self.topology_owner = TopologyOwner::Rust;
        true
    }

    /// `EngineOptions` from `KIN_SCHEDULER_LEASE_TTL_MS` / `KIN_SCHEDULER_CONFIG_BARRIER_TIMEOUT_MS`,
    /// both fields explicit (the same knobs `kin-scheduler` honours).
    pub fn engine_options(&self) -> scheduler_core::EngineOptions {
        scheduler_core::EngineOptions {
            lease_ttl_ms: self.scheduler_lease_ttl_ms,
            config_barrier_timeout_ms: self.scheduler_config_barrier_timeout_ms,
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
        let node_port = std::env::var("KIN_NODE_INTERNAL_PORT")
            .ok()
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(8788);
        let node_bin = std::env::var("KIN_NODE_BIN")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "node".to_owned());
        // The Node fallback entry is a runtime interface, not a source-tree assumption:
        // `KIN_NODE_SCRIPT` wins; otherwise `<root>/legacy/node/src/server.mjs` is the default,
        // falling back to `<root>/src/server.mjs` when only the pre-cleanup path exists.
        let node_script = resolve_path_override_from_raw(
            std::env::var("KIN_NODE_SCRIPT").ok().as_deref(),
            || {
                let primary = project_root
                    .join("legacy")
                    .join("node")
                    .join("src")
                    .join("server.mjs");
                if primary.exists() {
                    return primary;
                }
                let fallback = project_root.join("src").join("server.mjs");
                if fallback.exists() { fallback } else { primary }
            },
        );
        let manage_node = std::env::var("KIN_GATEWAY_MANAGE_NODE")
            .ok()
            .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
            .unwrap_or(true);

        let scheduler_socket = std::env::var("KIN_SCHEDULER_SOCK")
            .or_else(|_| std::env::var("KIN_SCHEDULER_SOCKET"))
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| run_dir.join("scheduler.sock"));
        let scheduler_cap_file = std::env::var("KIN_SCHEDULER_CAP_FILE")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| run_dir.join("scheduler.cap.json"));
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

        let (dataplane_mode, dataplane_platforms) = resolve_dataplane(
            std::env::var("KIN_RUST_DATAPLANE_MODE").ok().as_deref(),
            std::env::var("KIN_RUST_DATAPLANE_PLATFORMS")
                .ok()
                .as_deref(),
        );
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
        let crag_protocol_spec_path = std::env::var("CRAG_PROTOCOL_SPEC_PATH")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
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
        let topology_owner = TopologyOwner::parse_env(
            std::env::var("KIN_SCHEDULER_TOPOLOGY_OWNER")
                .ok()
                .as_deref(),
        );

        Ok(Self {
            project_root,
            data_dir,
            listen_host,
            listen_port,
            node_host: "127.0.0.1".to_owned(),
            node_port,
            node_bin,
            node_script,
            manage_node,
            scheduler_socket,
            scheduler_cap_file,
            scheduler_token_file,
            internal_token,
            dataplane_mode,
            dataplane_platforms,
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
            crag_protocol_spec_path,
            rate_capacity,
            rate_refill_per_sec,
            rate_capacity_explicit,
            max_body_bytes,
            scheduler_lease_ttl_ms,
            scheduler_config_barrier_timeout_ms,
            scheduler_reap_interval_ms,
            topology_owner,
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
    let cap = if ceiling_bytes > 0 {
        ceiling_bytes
    } else {
        DEFAULT_MAX_REQUEST_BYTES
    };
    let panel_bytes = routing
        .get("failover")
        .and_then(|f| f.get("max_request_mib"))
        .and_then(|v| v.as_f64())
        .filter(|&mib| mib.is_finite() && mib > 0.0)
        .map(|mib| {
            let clamped = (mib.round() as u64).clamp(MAX_REQUEST_MIB_MIN, MAX_REQUEST_MIB_MAX);
            (clamped as usize).saturating_mul(1024 * 1024)
        })
        .unwrap_or(DEFAULT_MAX_REQUEST_BYTES);
    cap.min(panel_bytes)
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
