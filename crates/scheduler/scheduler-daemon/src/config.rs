use std::env;
use std::fs;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct DaemonConfig {
    pub socket_path: Option<PathBuf>,
    pub listen_addr: Option<String>,
    pub token: String,
    pub cap_file: Option<PathBuf>,
    pub lease_ttl_ms: u64,
    pub reap_interval_ms: u64,
}

impl DaemonConfig {
    pub fn parse_from_args_and_env() -> Result<Self, String> {
        let args: Vec<String> = env::args().skip(1).collect();
        Self::parse_from(&args)
    }

    pub fn parse_from(args: &[String]) -> Result<Self, String> {
        Self::parse_with_env(args, |k| env::var(k).ok())
    }

    pub fn parse_with_env<F>(args: &[String], get_env: F) -> Result<Self, String>
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut socket_path = get_env("KIN_SCHEDULER_SOCK")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let mut listen_addr = get_env("KIN_SCHEDULER_LISTEN")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let mut token = get_env("KIN_SCHEDULER_TOKEN")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let mut token_file = get_env("KIN_SCHEDULER_TOKEN_FILE")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let mut cap_file = get_env("KIN_SCHEDULER_CAP_FILE")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let mut lease_ttl_ms: u64 = get_env("KIN_SCHEDULER_LEASE_TTL_MS")
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(120_000);
        let mut reap_interval_ms: u64 = get_env("KIN_SCHEDULER_REAP_INTERVAL_MS")
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(5_000);

        let mut i = 0usize;
        while i < args.len() {
            let raw = &args[i];
            let (flag, inline_val) = match raw.split_once('=') {
                Some((k, v)) => (k, Some(v)),
                None => (raw.as_str(), None),
            };
            if !flag.starts_with('-') {
                return Err(format!("unexpected positional argument '{raw}'"));
            }
            let norm = flag.trim_start_matches('-');
            if norm.is_empty() {
                return Err(format!("unknown argument '{raw}'"));
            }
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
                "h" | "help" => {
                    return Err(
                        "Usage: kin-scheduler [--socket PATH | --listen HOST:PORT] [--token HEX | --token-file PATH] [--cap-file PATH] [--lease-ttl-ms MS] [--reap-interval-ms MS]".to_owned(),
                    );
                }
                "socket" => {
                    let v = next_val()?;
                    let trimmed = v.trim();
                    if trimmed.is_empty() {
                        socket_path = None;
                    } else {
                        socket_path = Some(PathBuf::from(trimmed));
                        listen_addr = None;
                    }
                }
                "listen" => {
                    let v = next_val()?;
                    let trimmed = v.trim();
                    if trimmed.is_empty() {
                        listen_addr = None;
                    } else {
                        listen_addr = Some(trimmed.to_owned());
                        socket_path = None;
                    }
                }
                "token" => {
                    token = Some(next_val()?.trim().to_owned());
                }
                "token-file" | "token_file" => {
                    let v = next_val()?;
                    let trimmed = v.trim();
                    token_file = if trimmed.is_empty() {
                        None
                    } else {
                        Some(PathBuf::from(trimmed))
                    };
                }
                "cap-file" | "cap_file" => {
                    let v = next_val()?;
                    let trimmed = v.trim();
                    cap_file = if trimmed.is_empty() {
                        None
                    } else {
                        Some(PathBuf::from(trimmed))
                    };
                }
                "lease-ttl-ms" | "lease_ttl_ms" => {
                    let v = next_val()?;
                    lease_ttl_ms = v
                        .trim()
                        .parse()
                        .map_err(|_| format!("invalid lease-ttl-ms '{v}'"))?;
                }
                "reap-interval-ms" | "reap_interval_ms" => {
                    let v = next_val()?;
                    reap_interval_ms = v
                        .trim()
                        .parse()
                        .map_err(|_| format!("invalid reap-interval-ms '{v}'"))?;
                }
                other => {
                    return Err(format!("unknown argument '--{other}'"));
                }
            }
            i += 1;
        }

        let resolved_token = match token {
            Some(t) if !t.is_empty() => t,
            _ => match token_file {
                Some(path) => fs::read_to_string(&path)
                    .map_err(|e| format!("failed to read token file '{}': {e}", path.display()))?
                    .trim()
                    .to_owned(),
                None => String::new(),
            },
        };

        if resolved_token.is_empty() {
            return Err(
                "internal token is required (pass --token, --token-file, KIN_SCHEDULER_TOKEN, or KIN_SCHEDULER_TOKEN_FILE)".to_owned(),
            );
        }

        if socket_path.is_none() && listen_addr.is_none() {
            listen_addr = Some("127.0.0.1:0".to_owned());
        }

        Ok(Self {
            socket_path,
            listen_addr,
            token: resolved_token,
            cap_file,
            lease_ttl_ms: lease_ttl_ms.max(100),
            reap_interval_ms: reap_interval_ms.max(50),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn cli_listen_overrides_env_socket_and_cli_socket_overrides_env_listen() {
        let env_sock = HashMap::from([
            ("KIN_SCHEDULER_SOCK", "/tmp/from-env.sock"),
            ("KIN_SCHEDULER_TOKEN", "tok-1"),
        ]);
        let cfg = DaemonConfig::parse_with_env(&args(&["--listen", "127.0.0.1:9100"]), |k| {
            env_sock.get(k).map(|v| (*v).to_owned())
        })
        .unwrap();
        assert_eq!(cfg.socket_path, None);
        assert_eq!(cfg.listen_addr.as_deref(), Some("127.0.0.1:9100"));

        let env_listen = HashMap::from([
            ("KIN_SCHEDULER_LISTEN", "127.0.0.1:9200"),
            ("KIN_SCHEDULER_TOKEN", "tok-2"),
        ]);
        let cfg2 = DaemonConfig::parse_with_env(&args(&["--socket=/tmp/cli.sock"]), |k| {
            env_listen.get(k).map(|v| (*v).to_owned())
        })
        .unwrap();
        assert_eq!(cfg2.socket_path, Some(PathBuf::from("/tmp/cli.sock")));
        assert_eq!(cfg2.listen_addr, None);
    }

    #[test]
    fn rejects_positional_and_empty_dash_args_and_normalizes_empty_cap_file() {
        let env_tok = HashMap::from([("KIN_SCHEDULER_TOKEN", "tok-3")]);
        let get_env = |k: &str| env_tok.get(k).map(|v| (*v).to_owned());

        assert!(DaemonConfig::parse_with_env(&args(&["listen", "127.0.0.1:1"]), get_env).is_err());
        assert!(DaemonConfig::parse_with_env(&args(&["--"]), get_env).is_err());
        assert!(DaemonConfig::parse_with_env(&args(&["-"]), get_env).is_err());

        let cfg = DaemonConfig::parse_with_env(&args(&["--cap-file=", "--token-file=  "]), get_env)
            .unwrap();
        assert_eq!(cfg.cap_file, None);
        assert_eq!(cfg.listen_addr.as_deref(), Some("127.0.0.1:0"));
    }
}
