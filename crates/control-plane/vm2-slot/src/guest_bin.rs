//! `data/run/slot-guest-bin/` (compat point 12) — port of
//! `ensureSlotGuestBinDir` (`vm/vm-runtime.mjs:1420-1469`) and
//! `slotGuestBinMountArgs` (:1480-1501).
//!
//! The directory is bind-mounted read-only into every slot (Docker
//! `/usr/local/bin`, KVM runner `/opt/kin-guest/usr/local/bin`). Binaries are
//! replaced by `link(2)` (or copy) to `<dest>.<pid>.tmp` + `rename(2)`, so a
//! running slot sees the new file without a restart — a single-file bind
//! mount would pin the old inode. Identical files (same inode, or same size and
//! SHA-256) are left alone; a missing source removes nothing but its own entry.
//!
//! Deliberate difference (WKUP/CRAGFIX 12-12, vm2-slot DIFFERENCES D22): the
//! stage no longer carries `kin-worker`. Node still links it
//! (vm-runtime.mjs:1464), but nothing inside a local slot runs it any more:
//! OAuth refresh / usage / profile run on the control plane's own `bin/kin-worker`
//! (Panel SSOT, 11-28), the in-slot `kin-worker telemetry` was retired 10-29 and
//! is only ever killed (`RETIRE_LEGACY_TELEMETRY`), vm2d runs `kin-oauth-auth`
//! on the controller only, and the guest's kin-guest-setup / units never name
//! it. A leftover `kin-worker` entry is removed ([`RETIRED_GUEST_BINS`]). The
//! control plane's own `kin-worker` (`KIN_PANEL_WORKER_BIN`, `bin/kin-worker`) is
//! untouched; a Node rollback links it back on its next control start.

use std::fs;
use std::io::Read as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::jscompat_local::path as jspath;

/// Names inside the staging directory.
pub const GUEST_BINS: [&str; 2] = ["kin-kernel", "kin-oauth-auth"];

/// Entries an older control plane staged that no slot uses any more; removed from the stage
/// (only these names, only regular files or symlinks — never a directory, never anything else).
pub const RETIRED_GUEST_BINS: [&str; 1] = ["kin-worker"];

fn file_digest(p: &Path) -> std::io::Result<Vec<u8>> {
    let mut f = fs::File::open(p)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().to_vec())
}

/// What happened to one entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkOutcome {
    /// No source configured: entry untouched.
    Skipped,
    /// Source missing: entry removed.
    Removed,
    /// Already the same file.
    Unchanged,
    /// Replaced by rename.
    Replaced,
}

/// Stage one binary under `dir/name`.
pub fn link_guest_bin(
    dir: &str,
    name: &str,
    bin_path: Option<&str>,
) -> std::io::Result<LinkOutcome> {
    let Some(bin) = bin_path.filter(|b| !b.is_empty()) else {
        return Ok(LinkOutcome::Skipped);
    };
    let dest = jspath::join(&[dir, name]);
    let src = match fs::metadata(bin) {
        Ok(m) if m.is_file() => m,
        _ => {
            let _ = fs::remove_file(&dest);
            return Ok(LinkOutcome::Removed);
        }
    };
    let target = fs::canonicalize(bin)?;
    if let Ok(cur) = fs::symlink_metadata(&dest) {
        if cur.is_file() && cur.dev() == src.dev() && cur.ino() == src.ino() {
            return Ok(LinkOutcome::Unchanged);
        }
        if cur.is_file()
            && cur.len() == src.len()
            && file_digest(Path::new(&dest))? == file_digest(&target)?
        {
            return Ok(LinkOutcome::Unchanged);
        }
    }
    let tmp = format!("{dest}.{}.tmp", std::process::id());
    let _ = fs::remove_file(&tmp);
    let res = (|| {
        if fs::hard_link(&target, &tmp).is_err() {
            fs::copy(&target, &tmp)?;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(src.mode() & 0o777))?;
        }
        fs::rename(&tmp, &dest)
    })();
    let _ = fs::remove_file(&tmp);
    res.map(|_| LinkOutcome::Replaced)
}

/// `ensureSlotGuestBinDir(projectRoot, { kernelBin, oauthAuthBin })` minus `kin-worker` (see the
/// module note): stages `kin-kernel` / `kin-oauth-auth` and removes the retired entries.
pub fn ensure_slot_guest_bin_dir(
    project_root: &str,
    kernel_bin: Option<&str>,
    oauth_auth_bin: Option<&str>,
) -> std::io::Result<String> {
    let dir = crate::naming::slot_guest_bin_dir(project_root);
    {
        use std::os::unix::fs::DirBuilderExt as _;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(&dir)?;
    }
    link_guest_bin(&dir, "kin-kernel", kernel_bin)?;
    link_guest_bin(&dir, "kin-oauth-auth", oauth_auth_bin)?;
    prune_retired_guest_bins(&dir)?;
    Ok(dir)
}

/// Remove [`RETIRED_GUEST_BINS`] from an existing stage (vm2d runs it once at start, the analogue
/// of Node's `refreshSlotGuestBinDir` on control start). A missing stage is left missing.
/// Returns the names removed.
pub fn prune_retired_guest_bins(dir: &str) -> std::io::Result<Vec<&'static str>> {
    let mut removed = Vec::new();
    for name in RETIRED_GUEST_BINS {
        let dest = jspath::join(&[dir, name]);
        let Ok(meta) = fs::symlink_metadata(&dest) else {
            continue;
        };
        if !(meta.is_file() || meta.file_type().is_symlink()) {
            continue;
        }
        match fs::remove_file(&dest) {
            Ok(()) => removed.push(name),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(removed)
}

/// `-v <host stage>:<guestBinDir>:ro`.
pub fn guest_bin_mount_args(host_stage_dir: &str, guest_bin_dir: &str) -> Vec<String> {
    vec!["-v".into(), format!("{host_stage_dir}:{guest_bin_dir}:ro")]
}
