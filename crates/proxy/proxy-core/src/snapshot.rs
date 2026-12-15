use crate::config::Config;
use crate::error::ProxyError;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

pub const SNAPSHOT_SCHEMA_VERSION: u32 = 1;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Atomic `0600` on-disk `last_known_good` route snapshot for autonomous offline continuity.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct RouteSnapshotFile {
    pub schema_version: u32,
    pub saved_at_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    pub config_epoch: u64,
    pub route_rev: u64,
    pub lease_epoch: u64,
    pub offline_renew_only: bool,
    pub config: Config,
}

impl Default for RouteSnapshotFile {
    fn default() -> Self {
        Self {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            saved_at_ms: 0,
            node_id: None,
            config_epoch: 0,
            route_rev: 0,
            lease_epoch: 0,
            offline_renew_only: true,
            config: Config::default(),
        }
    }
}

/// Write `snapshot` atomically: create `.tmp.<pid>.<seq>` with mode `0600`, write JSON,
/// `sync_all()`, chmod `0600`, `rename()` into `path`, and best-effort fsync parent dir.
pub fn write_snapshot_atomic(path: &Path, snapshot: &RouteSnapshotFile) -> Result<(), ProxyError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let payload = serde_json::to_vec_pretty(snapshot)
        .map_err(|e| ProxyError::InvalidConfig(format!("serialize snapshot: {e}")))?;

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("snapshot.json");
    let tmp_name = format!(".{file_name}.tmp.{}.{seq}", std::process::id());
    let tmp_path = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(tmp_name),
        _ => Path::new(&tmp_name).to_path_buf(),
    };

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let write_res = (|| -> Result<(), ProxyError> {
        let mut f = opts.open(&tmp_path)?;
        f.write_all(&payload)?;
        f.sync_all()?;
        drop(f);
        enforce_mode_0600(&tmp_path)?;
        fs::rename(&tmp_path, path)?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                if let Ok(dir) = File::open(parent) {
                    let _ = dir.sync_all();
                }
            }
        }
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

/// Read and validate a persisted `last_known_good` snapshot from `path`.
pub fn load_snapshot(path: &Path) -> Result<RouteSnapshotFile, ProxyError> {
    let data = fs::read(path)?;
    let snap: RouteSnapshotFile = serde_json::from_slice(&data)
        .map_err(|e| ProxyError::InvalidConfig(format!("decode snapshot: {e}")))?;
    if snap.schema_version != SNAPSHOT_SCHEMA_VERSION {
        return Err(ProxyError::InvalidConfig(format!(
            "unsupported snapshot schema_version {}",
            snap.schema_version
        )));
    }
    Ok(snap)
}

#[cfg(unix)]
pub fn enforce_mode_0600(path: &Path) -> Result<(), ProxyError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
pub fn enforce_mode_0600(_path: &Path) -> Result<(), ProxyError> {
    Ok(())
}
