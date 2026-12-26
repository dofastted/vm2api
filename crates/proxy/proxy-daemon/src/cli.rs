use proxy_core::{Config, redact_proxy_url};
use std::env;
use std::fmt;
use std::fs;
use std::path::PathBuf;

pub const DEFAULT_TOKEN_ENV: &str = "KIN_PROXY_TOKEN";
pub const DEFAULT_DRAIN_TIMEOUT_MS: u64 = 10_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliAction {
    Run(Box<DaemonArgs>),
    PrintVersion,
    PrintCapabilities,
    PrintHelp,
}

/// CLI arguments drop-in compatible with Go `worker/cmd/kin-egress` (`-config`, `-socks`,
/// `-listen`, `-dns`, `-proxy-id`) plus extended control/snapshot/explicit-listener flags.
#[derive(Clone, PartialEq, Eq)]
pub struct DaemonArgs {
    pub config_path: Option<PathBuf>,
    pub proxy_url: Option<String>,
    pub listen_tcp: Option<String>,
    pub listen_dns: Option<String>,
    pub listen_socks: Option<String>,
    pub listen_http: Option<String>,
    pub proxy_id: Option<String>,
    pub control_sock: Option<PathBuf>,
    pub control_listen: Option<String>,
    pub snapshot_path: Option<PathBuf>,
    pub token: Option<String>,
    pub token_env: String,
    pub token_file: Option<PathBuf>,
    pub cap_file: Option<PathBuf>,
    pub drain_timeout_ms: u64,
    pub allow_empty_routes: bool,
}

impl fmt::Debug for DaemonArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DaemonArgs")
            .field("config_path", &self.config_path)
            .field(
                "proxy_url",
                &self.proxy_url.as_deref().map(redact_proxy_url),
            )
            .field("listen_tcp", &self.listen_tcp)
            .field("listen_dns", &self.listen_dns)
            .field("listen_socks", &self.listen_socks)
            .field("listen_http", &self.listen_http)
            .field("proxy_id", &self.proxy_id)
            .field("control_sock", &self.control_sock)
            .field("control_listen", &self.control_listen)
            .field("snapshot_path", &self.snapshot_path)
            .field("token", &self.token.as_ref().map(|_| "[REDACTED]"))
            .field("token_env", &self.token_env)
            .field("token_file", &self.token_file)
            .field("cap_file", &self.cap_file)
            .field("drain_timeout_ms", &self.drain_timeout_ms)
            .field("allow_empty_routes", &self.allow_empty_routes)
            .finish()
    }
}

impl Default for DaemonArgs {
    fn default() -> Self {
        Self {
            config_path: None,
            proxy_url: None,
            listen_tcp: None,
            listen_dns: None,
            listen_socks: None,
            listen_http: None,
            proxy_id: None,
            control_sock: None,
            control_listen: None,
            snapshot_path: None,
            token: None,
            token_env: DEFAULT_TOKEN_ENV.to_owned(),
            token_file: None,
            cap_file: None,
            drain_timeout_ms: DEFAULT_DRAIN_TIMEOUT_MS,
            allow_empty_routes: false,
        }
    }
}

pub fn usage_text() -> &'static str {
    "Usage: kin-proxy [-config PATH] [-socks URL] [-listen HOST:PORT] [-dns HOST:PORT] [-proxy-id ID] \
[--listen-socks HOST:PORT] [--listen-http HOST:PORT] [--control-sock PATH | --control-listen HOST:PORT] \
[--snapshot-path PATH] [--token STR | --token-env VAR | --token-file PATH] [--cap-file PATH] \
[--drain-timeout-ms MS] [--allow-empty-routes] [--version] [--print-capabilities]\n\
       kin-proxy slot-gate -config GATE_JSON  (cluster node: TLS gate in front of slot sockets)"
}

pub fn version_text() -> String {
    format!("kin-proxy {} (edition2024)", env!("CARGO_PKG_VERSION"))
}

impl DaemonArgs {
    pub fn parse_from_env_args() -> Result<CliAction, String> {
        let args: Vec<String> = env::args().skip(1).collect();
        Self::parse_from(&args)
    }

    /// Parse Go-style single-dash (`-config`) and POSIX double-dash (`--config`) flags,
    /// supporting both `--flag value` and `--flag=value` forms.
    pub fn parse_from(args: &[String]) -> Result<CliAction, String> {
        let mut out = Self {
            control_sock: env::var("KIN_PROXY_CONTROL_SOCK")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from),
            control_listen: env::var("KIN_PROXY_CONTROL_LISTEN")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            snapshot_path: env::var("KIN_PROXY_SNAPSHOT_PATH")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from),
            token_file: env::var("KIN_PROXY_TOKEN_FILE")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from),
            cap_file: env::var("KIN_PROXY_CAP_FILE")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from),
            drain_timeout_ms: env::var("KIN_PROXY_DRAIN_TIMEOUT_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(DEFAULT_DRAIN_TIMEOUT_MS),
            ..Self::default()
        };

        let mut i = 0usize;
        while i < args.len() {
            let raw = &args[i];
            if !raw.starts_with('-') {
                return Err(format!("unexpected positional argument {raw:?}"));
            }
            let (flag, inline_val) = match raw.split_once('=') {
                Some((k, v)) => (k, Some(v)),
                None => (raw.as_str(), None),
            };
            let norm = flag.trim_start_matches('-');
            let mut next_val = || -> Result<String, String> {
                if let Some(v) = inline_val {
                    Ok(v.to_owned())
                } else {
                    i += 1;
                    args.get(i)
                        .cloned()
                        .ok_or_else(|| format!("missing value for argument '{flag}'"))
                }
            };

            match norm {
                "h" | "help" => return Ok(CliAction::PrintHelp),
                "v" | "version" => return Ok(CliAction::PrintVersion),
                "print-capabilities" | "print_capabilities" => {
                    return Ok(CliAction::PrintCapabilities);
                }
                "config" => {
                    let v = next_val()?;
                    out.config_path = (!v.trim().is_empty()).then(|| PathBuf::from(v));
                }
                "socks" | "proxy-url" | "proxy_url" => {
                    let v = next_val()?;
                    out.proxy_url = (!v.trim().is_empty()).then_some(v);
                }
                "listen" | "listen-tcp" | "listen_tcp" => {
                    let v = next_val()?;
                    out.listen_tcp = (!v.trim().is_empty()).then_some(v);
                }
                "dns" | "listen-dns" | "listen_dns" => {
                    let v = next_val()?;
                    out.listen_dns = (!v.trim().is_empty()).then_some(v);
                }
                "listen-socks" | "listen_socks" => {
                    let v = next_val()?;
                    out.listen_socks = (!v.trim().is_empty()).then_some(v);
                }
                "listen-http" | "listen_http" => {
                    let v = next_val()?;
                    out.listen_http = (!v.trim().is_empty()).then_some(v);
                }
                "proxy-id" | "proxy_id" => {
                    let v = next_val()?;
                    out.proxy_id = (!v.trim().is_empty()).then_some(v);
                }
                "control-sock" | "control_sock" | "socket" => {
                    let v = next_val()?;
                    out.control_sock = (!v.trim().is_empty()).then(|| PathBuf::from(v));
                }
                "control-listen" | "control_listen" => {
                    let v = next_val()?;
                    out.control_listen = (!v.trim().is_empty()).then_some(v);
                }
                "snapshot-path" | "snapshot_path" => {
                    let v = next_val()?;
                    out.snapshot_path = (!v.trim().is_empty()).then(|| PathBuf::from(v));
                }
                "token" => {
                    let v = next_val()?;
                    out.token = (!v.trim().is_empty()).then(|| v.trim().to_owned());
                }
                "token-env" | "token_env" => {
                    let v = next_val()?;
                    if v.trim().is_empty() {
                        return Err("token-env cannot be empty".to_owned());
                    }
                    out.token_env = v.trim().to_owned();
                }
                "token-file" | "token_file" => {
                    let v = next_val()?;
                    out.token_file = (!v.trim().is_empty()).then(|| PathBuf::from(v));
                }
                "cap-file" | "cap_file" => {
                    let v = next_val()?;
                    out.cap_file = (!v.trim().is_empty()).then(|| PathBuf::from(v));
                }
                "drain-timeout-ms" | "drain_timeout_ms" => {
                    let v = next_val()?;
                    out.drain_timeout_ms = v
                        .parse()
                        .map_err(|_| format!("invalid drain-timeout-ms {v:?}"))?;
                }
                "allow-empty-routes" | "allow_empty_routes" => {
                    out.allow_empty_routes = match inline_val {
                        Some(v) => matches!(v, "1" | "true" | "yes"),
                        None => true,
                    };
                }
                other => return Err(format!("unknown argument '{other}'")),
            }
            i += 1;
        }

        Ok(CliAction::Run(Box::new(out)))
    }

    pub fn has_control_api(&self) -> bool {
        self.control_sock.is_some() || self.control_listen.is_some()
    }

    /// Resolve internal control API token from CLI `--token`, `--token-env`, or `--token-file`.
    /// Fails closed when the control API is enabled without a non-empty token.
    pub fn resolve_control_token(&self) -> Result<Option<String>, String> {
        if !self.has_control_api() {
            return Ok(None);
        }
        if let Some(ref t) = self.token {
            if !t.is_empty() {
                return Ok(Some(t.clone()));
            }
        }
        if let Ok(v) = env::var(&self.token_env) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Ok(Some(trimmed.to_owned()));
            }
        }
        if let Some(ref path) = self.token_file {
            let raw = fs::read_to_string(path)
                .map_err(|e| format!("read token file '{}': {e}", path.display()))?;
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Ok(Some(trimmed.to_owned()));
            }
        }
        Err(format!(
            "control API requires an internal token via --token, env {}, or --token-file",
            self.token_env
        ))
    }

    /// Load `egress.json` (if `--config` is set) and apply CLI flag overrides
    /// (exact parity with Go `worker/cmd/kin-egress/main.go:loadConfig`).
    pub fn load_config(&self) -> Result<Config, String> {
        let mut cfg = match &self.config_path {
            Some(path) => {
                let data = fs::read(path)
                    .map_err(|e| format!("read egress config '{}': {e}", path.display()))?;
                serde_json::from_slice::<Config>(&data)
                    .map_err(|e| format!("decode egress config '{}': {e}", path.display()))?
            }
            None => Config::default(),
        };
        self.apply_overrides(&mut cfg);
        Ok(cfg)
    }

    pub fn apply_overrides(&self, cfg: &mut Config) {
        if let Some(ref v) = self.proxy_url {
            cfg.proxy_url = v.clone();
        }
        if let Some(ref v) = self.listen_tcp {
            cfg.listen_tcp = v.clone();
        }
        if let Some(ref v) = self.listen_dns {
            cfg.listen_dns = v.clone();
        }
        if let Some(ref v) = self.listen_socks {
            cfg.listen_socks = v.clone();
        }
        if let Some(ref v) = self.listen_http {
            cfg.listen_http = v.clone();
        }
        if let Some(ref v) = self.proxy_id {
            cfg.proxy_id = v.clone();
        }
        if self.allow_empty_routes {
            cfg.allow_empty_routes = true;
        }
    }
}
