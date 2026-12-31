//! Staged into a bind-mounted directory and replaced via temp link/copy + `rename(2)`
//! so running slots see updates without restart (a single-file bind mount pins the old inode).

use std::fs;
use std::io::Read as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::jscompat_local::path as jspath;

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkOutcome {
    Skipped,
    Removed,
    Unchanged,
    Replaced,
}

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
