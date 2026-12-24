//! Process-level duties of the embedded scheduler: publishing the internal token and reaping
//! expired leases.

use scheduler_core::SchedulerEngine;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tracing::warn;

/// Reap expired leases and sticky bindings until the returned task is aborted.
pub fn spawn_lease_reaper(
    engine: Arc<SchedulerEngine>,
    reap_interval_ms: u64,
) -> tokio::task::JoinHandle<()> {
    let reap_interval = Duration::from_millis(reap_interval_ms.max(250));
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(reap_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            let _ = engine.reap_expired();
        }
    })
}

#[cfg(unix)]
pub(crate) fn set_mode_0600(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let perms = fs::Permissions::from_mode(0o600);
    fs::set_permissions(path, perms)
        .map_err(|e| format!("failed to chmod 0600 '{}': {e}", path.display()))
}

#[cfg(unix)]
pub fn write_secret_file(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create dir '{}': {e}", parent.display()))?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, content.as_bytes())
        .map_err(|e| format!("failed to write '{}': {e}", tmp.display()))?;
    set_mode_0600(&tmp)?;
    if let Err(e) = fs::rename(&tmp, path) {
        warn!(error = %e, "atomic secret rename failed; writing directly");
        fs::write(path, content.as_bytes())
            .map_err(|e2| format!("failed to write '{}': {e2}", path.display()))?;
        set_mode_0600(path)?;
        let _ = fs::remove_file(&tmp);
    }
    Ok(())
}
