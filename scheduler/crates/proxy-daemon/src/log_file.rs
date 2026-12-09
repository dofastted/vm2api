use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const DEFAULT_LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;
pub const DEFAULT_LOG_MAX_BACKUPS: u32 = 2;

struct RotatingLogInner {
    path: PathBuf,
    max_bytes: u64,
    max_backups: u32,
    file: Option<File>,
    size: u64,
}

/// Thread-safe, size-bounded rotating file writer (`egress.log` -> `.1` .. `.N`).
#[derive(Clone)]
pub struct RotatingLogWriter {
    inner: Arc<Mutex<RotatingLogInner>>,
}

impl RotatingLogWriter {
    pub fn open(
        path: impl AsRef<Path>,
        max_bytes: Option<u64>,
        max_backups: Option<u32>,
    ) -> io::Result<Self> {
        let path_buf = path.as_ref().to_path_buf();
        if path_buf.as_os_str().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "log file path is empty",
            ));
        }
        let max_bytes = max_bytes
            .filter(|&v| v > 0)
            .unwrap_or(DEFAULT_LOG_MAX_BYTES);
        let max_backups = max_backups
            .filter(|&v| v > 0)
            .unwrap_or(DEFAULT_LOG_MAX_BACKUPS);

        if let Some(parent) = path_buf.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        reject_symlink(&path_buf)?;

        let file = open_log_file(&path_buf, false)?;
        let size = file.metadata()?.len();

        Ok(Self {
            inner: Arc::new(Mutex::new(RotatingLogInner {
                path: path_buf,
                max_bytes,
                max_backups,
                file: Some(file),
                size,
            })),
        })
    }
}

impl RotatingLogInner {
    fn rotate(&mut self) -> io::Result<()> {
        // Drop active file handle before renaming.
        self.file = None;

        let oldest = backup_path(&self.path, self.max_backups);
        let _ = fs::remove_file(&oldest);

        for i in (1..self.max_backups).rev() {
            let src = backup_path(&self.path, i);
            let dst = backup_path(&self.path, i + 1);
            let _ = fs::rename(&src, &dst);
        }

        let first = backup_path(&self.path, 1);
        match fs::rename(&self.path, &first) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }

        let fresh = open_log_file(&self.path, true)?;
        self.file = Some(fresh);
        self.size = 0;
        Ok(())
    }
}

impl Write for RotatingLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.size > 0 && inner.size.saturating_add(buf.len() as u64) > inner.max_bytes {
            inner.rotate()?;
        }
        let file = match inner.file.as_mut() {
            Some(f) => f,
            None => {
                let reopened = open_log_file(&inner.path, false)?;
                inner.size = reopened.metadata()?.len();
                inner.file.insert(reopened)
            }
        };
        let n = file.write(buf)?;
        inner.size = inner.size.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(f) = inner.file.as_mut() {
            f.flush()?;
        }
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for RotatingLogWriter {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

fn backup_path(base: &Path, idx: u32) -> PathBuf {
    let mut os = base.as_os_str().to_os_string();
    os.push(format!(".{idx}"));
    PathBuf::from(os)
}

fn reject_symlink(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing symlink log file '{}'", path.display()),
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn open_log_file(path: &Path, truncate: bool) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).write(true);
    if truncate {
        opts.truncate(true);
    } else {
        opts.append(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}
