use crate::env::HostEnv;
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Meta {
    pub dev: u64,
    pub ino: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u64,
    pub size: u64,
    pub mtime_ns: i128,
    pub ctime_ns: i128,
}

impl Meta {
    pub fn from(m: &std::fs::Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            mode: m.mode(),
            uid: m.uid(),
            gid: m.gid(),
            nlink: m.nlink(),
            size: m.size(),
            mtime_ns: m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128,
            ctime_ns: m.ctime() as i128 * 1_000_000_000 + m.ctime_nsec() as i128,
        }
    }
    #[allow(clippy::unnecessary_cast)]
    pub fn is_file(&self) -> bool {
        self.mode & libc::S_IFMT as u32 == libc::S_IFREG as u32
    }
    #[allow(clippy::unnecessary_cast)]
    pub fn is_dir(&self) -> bool {
        self.mode & libc::S_IFMT as u32 == libc::S_IFDIR as u32
    }
    #[allow(clippy::unnecessary_cast)]
    pub fn is_symlink(&self) -> bool {
        self.mode & libc::S_IFMT as u32 == libc::S_IFLNK as u32
    }
    #[allow(clippy::unnecessary_cast)]
    pub fn is_socket(&self) -> bool {
        self.mode & libc::S_IFMT as u32 == libc::S_IFSOCK as u32
    }
    pub fn perm(&self) -> u32 {
        self.mode & 0o777
    }
}

pub fn errno_code(e: &io::Error) -> String {
    match e.raw_os_error() {
        Some(libc::ENOENT) => "ENOENT".into(),
        Some(libc::ELOOP) => "ELOOP".into(),
        Some(libc::EACCES) => "EACCES".into(),
        Some(libc::EPERM) => "EPERM".into(),
        Some(libc::EEXIST) => "EEXIST".into(),
        Some(libc::ENOTDIR) => "ENOTDIR".into(),
        Some(libc::EISDIR) => "EISDIR".into(),
        Some(libc::ENOTEMPTY) => "ENOTEMPTY".into(),
        Some(libc::EXDEV) => "EXDEV".into(),
        Some(libc::EAGAIN) => "EAGAIN".into(),
        Some(libc::ENXIO) => "ENXIO".into(),
        Some(libc::EMLINK) => "EMLINK".into(),
        Some(n) => format!("E{n}"),
        None => match e.kind() {
            io::ErrorKind::NotFound => "ENOENT".into(),
            io::ErrorKind::AlreadyExists => "EEXIST".into(),
            io::ErrorKind::PermissionDenied => "EACCES".into(),
            _ => "EIO".into(),
        },
    }
}

pub fn is_enoent(e: &io::Error) -> bool {
    e.raw_os_error() == Some(libc::ENOENT) || e.kind() == io::ErrorKind::NotFound
}

pub fn open_read_nofollow(p: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)
}

pub fn fstat(f: &File) -> io::Result<Meta> {
    Ok(Meta::from(&f.metadata()?))
}

pub fn lstat(p: &Path) -> io::Result<Meta> {
    Ok(Meta::from(&std::fs::symlink_metadata(p)?))
}

pub fn stat(p: &Path) -> io::Result<Meta> {
    Ok(Meta::from(&std::fs::metadata(p)?))
}

pub fn read_at_start(f: &mut File, len: usize) -> io::Result<Vec<u8>> {
    let mut out = vec![0u8; len];
    let mut got = 0;
    while got < len {
        let n = f.read(&mut out[got..])?;
        if n == 0 {
            break;
        }
        got += n;
    }
    out.truncate(got);
    Ok(out)
}

pub fn decode_utf8_fatal(bytes: &[u8]) -> Option<String> {
    let s = std::str::from_utf8(bytes).ok()?;
    Some(s.strip_prefix('\u{feff}').unwrap_or(s).to_string())
}

pub fn sync_dir(dir: &Path) -> io::Result<()> {
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)?;
    f.sync_all()
}

pub fn publish(
    env: &HostEnv,
    file: &Path,
    value: &[u8],
    mode: u32,
    create_only: bool,
) -> io::Result<()> {
    let dir = file.parent().unwrap_or(Path::new("/"));
    let temp = dir.join(format!(".{}.tmp", env.random_uuid()));
    let result = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&temp)?;
        f.set_permissions(std::fs::Permissions::from_mode(mode))?;
        f.write_all(value)?;
        f.sync_all()?;
        if create_only {
            std::fs::hard_link(&temp, file)
        } else {
            std::fs::rename(&temp, file)
        }
    })();
    let _ = std::fs::remove_file(&temp);
    let synced = sync_dir(dir);
    result?;
    synced
}

pub fn remove(file: &Path) -> io::Result<()> {
    match std::fs::remove_file(file) {
        Ok(()) => {}
        Err(e) if is_enoent(&e) => {}
        Err(e) => return Err(e),
    }
    sync_dir(file.parent().unwrap_or(Path::new("/")))
}

pub fn rm_force(p: &Path) {
    let _ = std::fs::remove_file(p);
}

pub fn exists(p: &Path) -> bool {
    std::fs::metadata(p).is_ok()
}

fn cstr(p: &Path) -> io::Result<CString> {
    CString::new(p.as_os_str().as_bytes()).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}

pub fn openat(dirfd: &OwnedFd, name: &str, flags: i32, mode: u32) -> io::Result<OwnedFd> {
    let c = CString::new(name).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: valid fd and NUL-terminated name; the returned fd is owned below.
    let fd = unsafe { libc::openat(dirfd.as_raw_fd(), c.as_ptr(), flags, mode as libc::c_uint) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a fresh descriptor we own.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub fn open_path(p: &Path, flags: i32) -> io::Result<OwnedFd> {
    let c = cstr(p)?;
    // SAFETY: NUL-terminated path; fd ownership transferred below.
    let fd = unsafe { libc::open(c.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fresh descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub fn fstat_fd(fd: &OwnedFd) -> io::Result<Meta> {
    let dup = fd.try_clone()?;
    let f = File::from(dup);
    fstat(&f)
}

pub const DIR_FLAGS: i32 = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;

pub fn walk_dirs(
    absolute: &Path,
    mut check: impl FnMut(&OwnedFd) -> io::Result<()>,
) -> io::Result<OwnedFd> {
    let mut fd = open_path(Path::new("/"), DIR_FLAGS)?;
    for part in absolute.iter().skip(1) {
        let name = part.to_string_lossy();
        if name.is_empty() || name == "/" {
            continue;
        }
        fd = openat(&fd, &name, DIR_FLAGS, 0)?;
        check(&fd)?;
    }
    Ok(fd)
}

pub fn resolve(p: &Path) -> PathBuf {
    let base = if p.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
    };
    let mut out = PathBuf::from("/");
    for c in base.join(p).components() {
        match c {
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                out = PathBuf::from("/")
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::Normal(n) => out.push(n),
        }
    }
    out
}

pub fn is_drvfs(p: &Path) -> bool {
    let s = p.to_string_lossy();
    let b = s.as_bytes();
    b.len() >= 6
        && b[..5].eq_ignore_ascii_case(b"/mnt/")
        && b[5].is_ascii_alphabetic()
        && (b.len() == 6 || b[6] == b'/')
}
