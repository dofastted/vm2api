//! Home dir is guest-shared: open with `O_NOFOLLOW | O_NONBLOCK` and validate the fd
//! so a swapped symlink cannot make the host read or overwrite its own files.

use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;

const MAX_BACKUP_BYTES: u64 = 4 * 1024 * 1024;
/// Avoid racing a writer that truncates before writing (fresh mtime).
pub const SETTLE_MS: f64 = 30_000.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Repair {
    Repaired { backup: String },
    Skipped { reason: &'static str },
}

enum Inspect {
    Missing,
    NotRegular,
    TooLarge,
    Bad(fs::Metadata),
    Ok(Vec<u8>),
}

impl Inspect {
    fn state(&self) -> &'static str {
        match self {
            Inspect::Missing => "missing",
            Inspect::NotRegular => "not_regular",
            Inspect::TooLarge => "too_large",
            Inspect::Bad(_) => "bad",
            Inspect::Ok(_) => "ok",
        }
    }
}

fn real_directory(dir: &Path) -> bool {
    fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir())
}

fn open_nofollow(file: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(file)
}

fn parses_to_object(raw: &[u8]) -> bool {
    let text = String::from_utf8_lossy(raw);
    matches!(
        crate::jscompat_local::json::parse(&text),
        Ok(crate::jscompat_local::json::JsValue::Object(_))
    )
}

fn inspect(file: &Path, max_bytes: Option<u64>) -> Inspect {
    let mut f = match open_nofollow(file) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Inspect::Missing,
        Err(_) => return Inspect::NotRegular,
    };
    let Ok(st) = f.metadata() else {
        return Inspect::NotRegular;
    };
    if !st.is_file() {
        return Inspect::NotRegular;
    }
    if max_bytes.is_some_and(|m| st.len() > m) {
        return Inspect::TooLarge;
    }
    if st.len() == 0 {
        return Inspect::Bad(st);
    }
    let mut raw = Vec::with_capacity(st.len() as usize);
    if f.read_to_end(&mut raw).is_err() {
        return Inspect::Bad(st);
    }
    if parses_to_object(&raw) {
        Inspect::Ok(raw)
    } else {
        Inspect::Bad(st)
    }
}

fn mtime_ms(st: &fs::Metadata) -> f64 {
    st.mtime() as f64 * 1000.0 + st.mtime_nsec() as f64 / 1_000_000.0
}

fn backup_stamp(name: &str) -> Option<&str> {
    let stamp = name.strip_prefix(".claude.json.backup.")?;
    ((10..=16).contains(&stamp.len()) && stamp.bytes().all(|b| b.is_ascii_digit())).then_some(stamp)
}

pub fn repair_claude_config_from_backup(
    home_dir: &Path,
    now_ms: f64,
    settle_ms: f64,
) -> std::io::Result<Repair> {
    let dir = home_dir.join(".claude");
    if !real_directory(&dir) {
        return Ok(Repair::Skipped { reason: "missing" });
    }
    let primary = dir.join(".claude.json");
    let current = inspect(&primary, None);
    let st = match current {
        Inspect::Bad(st) => st,
        other => {
            return Ok(Repair::Skipped {
                reason: other.state(),
            });
        }
    };
    if now_ms - mtime_ms(&st) < settle_ms {
        return Ok(Repair::Skipped { reason: "settling" });
    }
    let backups = dir.join("backups");
    if !real_directory(&backups) {
        return Ok(Repair::Skipped {
            reason: "no_backup",
        });
    }
    let mut candidates: Vec<(String, f64)> = fs::read_dir(&backups)?
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter_map(|name| {
            let n: f64 = backup_stamp(&name)?.parse().ok()?;
            Some((name, n))
        })
        .collect();
    candidates.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    for (name, _) in candidates {
        let Inspect::Ok(raw) = inspect(&backups.join(&name), Some(MAX_BACKUP_BYTES)) else {
            continue;
        };
        let mut tmp_name = primary.as_os_str().to_owned();
        tmp_name.push(format!(".{}.repair.tmp", std::process::id()));
        let tmp = std::path::PathBuf::from(tmp_name);
        match fs::remove_file(&tmp) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(st.mode() & 0o777)
            .open(&tmp)?;
        let _ = std::os::unix::fs::fchown(&f, Some(st.uid()), Some(st.gid()));
        f.write_all(&raw)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, &primary)?;
        return Ok(Repair::Repaired { backup: name });
    }
    Ok(Repair::Skipped {
        reason: "no_backup",
    })
}
