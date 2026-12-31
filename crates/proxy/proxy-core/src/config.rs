use crate::error::ProxyError;
use compact_str::CompactString;
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use std::net::IpAddr;
use std::time::Duration;
use subtle::ConstantTimeEq;
use url::Url;

pub fn constant_time_eq(expected: &str, actual: &str) -> bool {
    let a = expected.as_bytes();
    let b = actual.as_bytes();
    if a.len() != b.len() {
        let _ = a.ct_eq(a);
        return false;
    }
    bool::from(a.ct_eq(b))
}

pub fn redact_proxy_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(parsed) = ParsedProxyUrl::parse(trimmed) {
        return parsed.redacted_url.to_string();
    }
    if trimmed.contains('@') {
        return "[REDACTED_URL]".to_owned();
    }
    trimmed.to_owned()
}

/// Tail hostname DoH entries keep DNS alive through SOCKS5 proxies that reject raw IP CONNECTs.
pub const DEFAULT_DNS_UPSTREAMS: &[&str] = &[
    "https://1.1.1.1/dns-query",
    "https://8.8.8.8/dns-query",
    "8.8.8.8:53",
    "1.1.1.1:53",
    "https://cloudflare-dns.com/dns-query",
    "https://dns.google/dns-query",
];

pub const DEFAULT_DIAL_TIMEOUT_MS: u64 = 15_000;
/// Below typical ~15m residential NAT idle timeout; intentionally no total stream duration cap.
pub const DEFAULT_IDLE_CLOSE_MS: u64 = 7 * 60 * 1000;
pub const DEFAULT_DNS_ATTEMPT_TIMEOUT_MS: u64 = 4_000;
pub const DEFAULT_DNS_MAX_INFLIGHT: usize = 2_048;
pub const DEFAULT_DNS_CACHE_PER_EXIT: usize = 256;
pub const DEFAULT_DNS_CACHE_GLOBAL_MAX: usize = 262_144;
pub const DEFAULT_DOMAIN_FORWARD_PER_EXIT: usize = 512;
pub const DEFAULT_MAX_CONNS_GLOBAL: usize = 200_000;
pub const DEFAULT_MAX_CONNS_PER_EXIT: usize = 4_096;
pub const DEFAULT_MAX_CONNS_PER_ENTITY: usize = 512;
pub const DEFAULT_BUFFER_SIZE: usize = 16 * 1024;
pub const DEFAULT_BUFFER_POOL_MAX: usize = 4_096;
pub const DEFAULT_OAUTH_BLOCK_SNIFF_MS: u64 = 30;

fn default_true() -> bool {
    true
}
fn default_dial_timeout_ms() -> u64 {
    DEFAULT_DIAL_TIMEOUT_MS
}
fn default_idle_close_ms() -> u64 {
    DEFAULT_IDLE_CLOSE_MS
}
fn default_dns_attempt_timeout_ms() -> u64 {
    DEFAULT_DNS_ATTEMPT_TIMEOUT_MS
}
fn default_dns_max_inflight() -> usize {
    DEFAULT_DNS_MAX_INFLIGHT
}
fn default_dns_cache_per_exit() -> usize {
    DEFAULT_DNS_CACHE_PER_EXIT
}
fn default_dns_cache_global_max() -> usize {
    DEFAULT_DNS_CACHE_GLOBAL_MAX
}
fn default_domain_forward_per_exit() -> usize {
    DEFAULT_DOMAIN_FORWARD_PER_EXIT
}
fn default_max_conns_global() -> usize {
    DEFAULT_MAX_CONNS_GLOBAL
}
fn default_max_conns_per_exit() -> usize {
    DEFAULT_MAX_CONNS_PER_EXIT
}
fn default_max_conns_per_entity() -> usize {
    DEFAULT_MAX_CONNS_PER_ENTITY
}
fn default_buffer_size() -> usize {
    DEFAULT_BUFFER_SIZE
}
fn default_buffer_pool_max() -> usize {
    DEFAULT_BUFFER_POOL_MAX
}
fn default_oauth_block_sniff_ms() -> u64 {
    DEFAULT_OAUTH_BLOCK_SNIFF_MS
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityKind {
    Vm,
    Docker,
    Kvm,
    Codex,
    Gemini,
    ApiDirect,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PinMode {
    #[default]
    Strict,
    AutoFailover,
    StickyOnNew,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct FsmConfig {
    pub boot_grace_ms: u64,
    pub degraded_threshold: u32,
    pub cooldown_threshold: u32,
    pub quarantine_threshold: u32,
    pub cooldown_base_ms: u64,
    pub cooldown_max_ms: u64,
    /// Delay before a network-class quarantine tries one `HALF_OPEN` probe (0 = sticky); auth/TLS never auto-recover.
    /// Single-exit mode bypasses quarantine/backoff (except TLS verify) and paces retries to 1/s.
    pub quarantine_recheck_ms: u64,
    pub fleet_window_ms: u64,
    pub fleet_threshold_pct: u32,
    pub fleet_min_active: usize,
}

impl Default for FsmConfig {
    fn default() -> Self {
        Self {
            boot_grace_ms: 10 * 60 * 1000,
            degraded_threshold: 1,
            cooldown_threshold: 2,
            quarantine_threshold: 6,
            cooldown_base_ms: 15_000,
            cooldown_max_ms: 5 * 60 * 1000,
            quarantine_recheck_ms: 5 * 60 * 1000,
            fleet_window_ms: 60_000,
            fleet_threshold_pct: 25,
            fleet_min_active: 4,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ProbeConfig {
    pub enabled: bool,
    pub interval_ms: u64,
    pub timeout_ms: u64,
    pub concurrency: usize,
    pub jitter_pct: u8,
    pub default_target: String,
    pub default_tls_sni: String,
}

impl Default for ProbeConfig {
    fn default() -> Self {
        Self {
            // Disabled by default to avoid double-probe storms alongside control-plane probing.
            enabled: false,
            interval_ms: 600_000,
            timeout_ms: 8_000,
            concurrency: 32,
            jitter_pct: 20,
            default_target: "1.1.1.1:443".to_owned(),
            default_tls_sni: "cloudflare-dns.com".to_owned(),
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Route {
    pub vm_ip: String,
    pub proxy_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entity_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entity_kind: Option<EntityKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    pub tls_probe_required: bool,
    pub pin_mode: PinMode,
    pub policy_blocked: bool,
    pub manually_disabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain_forward: Option<bool>,
    /// Evaluated before DNS cache; `Some(vec![])` explicitly disables top-level `dns_empty_types`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_empty_types: Option<Vec<u16>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explicit_password: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bind_source_ip: Option<String>,
    pub lease_epoch: u64,
}

impl fmt::Debug for Route {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Route")
            .field("vm_ip", &self.vm_ip)
            .field("proxy_url", &redact_proxy_url(&self.proxy_url))
            .field("proxy_id", &self.proxy_id)
            .field("entity_id", &self.entity_id)
            .field("entity_kind", &self.entity_kind)
            .field("tenant_id", &self.tenant_id)
            .field("tls_probe_required", &self.tls_probe_required)
            .field("pin_mode", &self.pin_mode)
            .field("policy_blocked", &self.policy_blocked)
            .field("manually_disabled", &self.manually_disabled)
            .field("domain_forward", &self.domain_forward)
            .field("dns_empty_types", &self.dns_empty_types)
            .field("route_key", &self.route_key)
            .field(
                "explicit_password",
                &self.explicit_password.as_ref().map(|_| "[REDACTED]"),
            )
            .field("bind_source_ip", &self.bind_source_ip)
            .field("lease_epoch", &self.lease_epoch)
            .finish()
    }
}

/// Intentionally omits `deny_unknown_fields` for rolling upgrades.
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub proxy_id: String,
    pub proxy_url: String,
    #[serde(alias = "listen")]
    pub listen_tcp: String,
    #[serde(alias = "dns_listen")]
    pub listen_dns: String,
    pub listen_socks: String,
    pub listen_http: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explicit_auth_password: Option<String>,
    pub dns_upstream: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dns_upstreams: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dns_empty_types: Vec<u16>,
    pub domain_forward: bool,
    pub dns_cache_disabled: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<Route>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    pub config_epoch: u64,
    pub route_rev: u64,
    pub lease_epoch: u64,
    pub tls_probe_required: bool,
    pub policy_blocked: bool,
    pub manually_disabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    pub pin_mode: PinMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bind_source_ip: Option<String>,
    #[serde(default = "default_dial_timeout_ms")]
    pub dial_timeout_ms: u64,
    #[serde(default = "default_idle_close_ms")]
    pub idle_close_ms: u64,
    #[serde(default = "default_dns_attempt_timeout_ms")]
    pub dns_attempt_timeout_ms: u64,
    #[serde(default = "default_dns_max_inflight")]
    pub dns_max_inflight: usize,
    #[serde(default = "default_dns_cache_per_exit")]
    pub dns_cache_per_exit: usize,
    #[serde(default = "default_dns_cache_global_max")]
    pub dns_cache_global_max: usize,
    #[serde(default = "default_domain_forward_per_exit")]
    pub domain_forward_per_exit: usize,
    #[serde(default = "default_max_conns_global")]
    pub max_conns_global: usize,
    #[serde(default = "default_max_conns_per_exit")]
    pub max_conns_per_exit: usize,
    #[serde(default = "default_max_conns_per_entity")]
    pub max_conns_per_entity: usize,
    #[serde(default = "default_buffer_size")]
    pub buffer_size: usize,
    #[serde(default = "default_buffer_pool_max")]
    pub buffer_pool_max: usize,
    #[serde(default = "default_oauth_block_sniff_ms")]
    pub oauth_block_sniff_ms: u64,
    pub allow_loopback_targets: bool,
    #[serde(default = "default_true")]
    pub offline_renew_only: bool,
    pub allow_empty_routes: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_max_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_max_backups: Option<u32>,
    pub fsm: FsmConfig,
    pub probe: ProbeConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            proxy_id: String::new(),
            proxy_url: String::new(),
            listen_tcp: String::new(),
            listen_dns: String::new(),
            listen_socks: String::new(),
            listen_http: String::new(),
            explicit_auth_password: None,
            dns_upstream: String::new(),
            dns_upstreams: Vec::new(),
            dns_empty_types: Vec::new(),
            domain_forward: false,
            dns_cache_disabled: false,
            routes: Vec::new(),
            node_id: None,
            config_epoch: 0,
            route_rev: 0,
            lease_epoch: 0,
            tls_probe_required: false,
            policy_blocked: false,
            manually_disabled: false,
            tenant_id: None,
            pin_mode: PinMode::Strict,
            bind_source_ip: None,
            dial_timeout_ms: DEFAULT_DIAL_TIMEOUT_MS,
            idle_close_ms: DEFAULT_IDLE_CLOSE_MS,
            dns_attempt_timeout_ms: DEFAULT_DNS_ATTEMPT_TIMEOUT_MS,
            dns_max_inflight: DEFAULT_DNS_MAX_INFLIGHT,
            dns_cache_per_exit: DEFAULT_DNS_CACHE_PER_EXIT,
            dns_cache_global_max: DEFAULT_DNS_CACHE_GLOBAL_MAX,
            domain_forward_per_exit: DEFAULT_DOMAIN_FORWARD_PER_EXIT,
            max_conns_global: DEFAULT_MAX_CONNS_GLOBAL,
            max_conns_per_exit: DEFAULT_MAX_CONNS_PER_EXIT,
            max_conns_per_entity: DEFAULT_MAX_CONNS_PER_ENTITY,
            buffer_size: DEFAULT_BUFFER_SIZE,
            buffer_pool_max: DEFAULT_BUFFER_POOL_MAX,
            oauth_block_sniff_ms: DEFAULT_OAUTH_BLOCK_SNIFF_MS,
            allow_loopback_targets: false,
            offline_renew_only: true,
            allow_empty_routes: false,
            log_file: None,
            log_max_bytes: None,
            log_max_backups: None,
            fsm: FsmConfig::default(),
            probe: ProbeConfig::default(),
        }
    }
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("proxy_id", &self.proxy_id)
            .field("proxy_url", &redact_proxy_url(&self.proxy_url))
            .field("listen_tcp", &self.listen_tcp)
            .field("listen_dns", &self.listen_dns)
            .field("listen_socks", &self.listen_socks)
            .field("listen_http", &self.listen_http)
            .field(
                "explicit_auth_password",
                &self.explicit_auth_password.as_ref().map(|_| "[REDACTED]"),
            )
            .field("dns_upstream", &self.dns_upstream)
            .field("dns_upstreams", &self.dns_upstreams)
            .field("dns_empty_types", &self.dns_empty_types)
            .field("domain_forward", &self.domain_forward)
            .field("dns_cache_disabled", &self.dns_cache_disabled)
            .field("routes", &self.routes)
            .field("node_id", &self.node_id)
            .field("config_epoch", &self.config_epoch)
            .field("route_rev", &self.route_rev)
            .field("lease_epoch", &self.lease_epoch)
            .finish_non_exhaustive()
    }
}

impl Config {
    pub fn resolved_dns_upstreams(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .dns_upstreams
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        if out.is_empty() {
            out = self
                .dns_upstream
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
        }
        if out.is_empty() {
            out = DEFAULT_DNS_UPSTREAMS
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
        }
        out
    }

    pub fn dial_timeout(&self) -> Duration {
        Duration::from_millis(self.dial_timeout_ms.max(100))
    }

    pub fn idle_close(&self) -> Duration {
        Duration::from_millis(self.idle_close_ms)
    }

    pub fn dns_attempt_timeout(&self) -> Duration {
        Duration::from_millis(self.dns_attempt_timeout_ms.max(100))
    }

    pub fn oauth_block_sniff_timeout(&self) -> Duration {
        Duration::from_millis(self.oauth_block_sniff_ms)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProxyScheme {
    Socks5,
    Socks5h,
    Http,
}

impl ProxyScheme {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Socks5 => "socks5",
            Self::Socks5h => "socks5h",
            Self::Http => "http",
        }
    }

    pub fn is_http(self) -> bool {
        matches!(self, Self::Http)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ParsedProxyUrl {
    pub scheme: ProxyScheme,
    pub host: String,
    pub port: u16,
    pub address: String,
    pub username: String,
    pub password: String,
    pub canonical_hash: CompactString,
    pub redacted_url: CompactString,
}

impl fmt::Debug for ParsedProxyUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedProxyUrl")
            .field("scheme", &self.scheme)
            .field("address", &self.address)
            .field("username", &self.username)
            .field(
                "password",
                &if self.password.is_empty() {
                    ""
                } else {
                    "[REDACTED]"
                },
            )
            .field("canonical_hash", &self.canonical_hash)
            .field("redacted_url", &self.redacted_url)
            .finish()
    }
}

impl ParsedProxyUrl {
    pub fn parse(raw: &str) -> Result<Self, ProxyError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ProxyError::InvalidConfig(
                "proxy_url is required".to_owned(),
            ));
        }
        let u = Url::parse(trimmed)
            .map_err(|e| ProxyError::InvalidConfig(format!("parse proxy URL: {e}")))?;
        let scheme = match u.scheme().to_ascii_lowercase().as_str() {
            "socks5" => ProxyScheme::Socks5,
            "socks5h" => ProxyScheme::Socks5h,
            "http" => ProxyScheme::Http,
            other => {
                return Err(ProxyError::InvalidConfig(format!(
                    "unsupported proxy scheme {other:?}"
                )));
            }
        };
        let host_raw = u.host_str().ok_or_else(|| {
            ProxyError::InvalidConfig("proxy URL requires host and port".to_owned())
        })?;
        let host = host_raw
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_ascii_lowercase();
        if host.is_empty() {
            return Err(ProxyError::InvalidConfig(
                "proxy URL requires host and port".to_owned(),
            ));
        }
        let port = match u.port() {
            Some(p) if p > 0 => p,
            None if scheme.is_http() => 80,
            _ => {
                return Err(ProxyError::InvalidConfig(
                    "proxy URL requires host and port".to_owned(),
                ));
            }
        };
        let username = percent_decode_str(u.username())
            .decode_utf8()
            .map_err(|e| ProxyError::InvalidConfig(format!("invalid proxy username utf8: {e}")))?
            .into_owned();
        let password = match u.password() {
            Some(p) => percent_decode_str(p)
                .decode_utf8()
                .map_err(|e| {
                    ProxyError::InvalidConfig(format!("invalid proxy password utf8: {e}"))
                })?
                .into_owned(),
            None => String::new(),
        };
        if username.len() > 255 || password.len() > 255 {
            return Err(ProxyError::InvalidConfig(
                "SOCKS5 username/password exceeds 255 bytes".to_owned(),
            ));
        }
        let address = format_host_port(&host, port);

        let mut hasher = Sha256::new();
        hasher.update(scheme.as_str().as_bytes());
        hasher.update(b"\0");
        hasher.update(host.as_bytes());
        hasher.update(b"\0");
        hasher.update(port.to_be_bytes());
        hasher.update(b"\0");
        hasher.update(username.as_bytes());
        hasher.update(b"\0");
        hasher.update(password.as_bytes());
        let digest = hasher.finalize();
        let canonical_hash = CompactString::from(format!("px-{}", &hex::encode(digest)[..16]));

        let redacted_url = if !username.is_empty() || !password.is_empty() {
            CompactString::from(format!(
                "{}://{}:***@{}",
                scheme.as_str(),
                username,
                address
            ))
        } else {
            CompactString::from(format!("{}://{}", scheme.as_str(), address))
        };

        Ok(Self {
            scheme,
            host,
            port,
            address,
            username,
            password,
            canonical_hash,
            redacted_url,
        })
    }
}

pub fn format_host_port(host: &str, port: u16) -> String {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if bare.contains(':') {
        format!("[{bare}]:{port}")
    } else {
        format!("{bare}:{port}")
    }
}

pub fn split_host_port(target: &str) -> Result<(String, u16), ProxyError> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err(ProxyError::InvalidTarget("empty target address".to_owned()));
    }
    let (host, port_str) = if let Some(rest) = trimmed.strip_prefix('[') {
        let (h, after) = rest
            .split_once(']')
            .ok_or_else(|| ProxyError::InvalidTarget(format!("unclosed bracket in {target:?}")))?;
        let p = after
            .strip_prefix(':')
            .ok_or_else(|| ProxyError::InvalidTarget(format!("missing port in {target:?}")))?;
        (h, p)
    } else {
        let (h, p) = trimmed
            .rsplit_once(':')
            .ok_or_else(|| ProxyError::InvalidTarget(format!("missing port in {target:?}")))?;
        if h.contains(':') {
            return Err(ProxyError::InvalidTarget(format!(
                "unbracketed IPv6 target {target:?}"
            )));
        }
        (h, p)
    };
    if host.is_empty() {
        return Err(ProxyError::InvalidTarget(format!(
            "empty host in target {target:?}"
        )));
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| ProxyError::InvalidTarget(format!("invalid target port {port_str:?}")))?;
    if port == 0 {
        return Err(ProxyError::InvalidTarget(
            "target port 0 is invalid".to_owned(),
        ));
    }
    Ok((host.to_owned(), port))
}

pub fn unmap_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
    }
}

pub fn parse_unmapped_ip(raw: &str) -> Result<IpAddr, ProxyError> {
    let ip: IpAddr = raw
        .trim()
        .parse()
        .map_err(|e| ProxyError::InvalidConfig(format!("unparsable IP {raw:?}: {e}")))?;
    Ok(unmap_ip(ip))
}
