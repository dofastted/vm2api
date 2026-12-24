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
