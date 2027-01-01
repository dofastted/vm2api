use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

pub trait Leadership: Send + Sync {
    fn is_leader(&self) -> bool;
}

pub struct StaticLeader(pub AtomicBool);

impl StaticLeader {
    pub fn new(leader: bool) -> Self {
        Self(AtomicBool::new(leader))
    }
    pub fn set(&self, leader: bool) {
        self.0.store(leader, Ordering::SeqCst);
    }
}

impl Leadership for StaticLeader {
    fn is_leader(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

pub struct DataDirLock {
    _dir: File,
}

impl DataDirLock {
    pub fn try_acquire(data_dir: &Path) -> std::io::Result<Option<Self>> {
        let dir = File::open(data_dir)?;
        // SAFETY: valid fd owned by `dir` for the duration of the call.
        let rc = unsafe { libc::flock(dir.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(Some(Self { _dir: dir }));
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
            Ok(None)
        } else {
            Err(err)
        }
    }
}

impl Leadership for DataDirLock {
    fn is_leader(&self) -> bool {
        true
    }
}
