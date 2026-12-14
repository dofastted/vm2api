//! Who may run background refresh: the leader (architecture.md §4.5 — the process holding the flock on the
//! `<project>/data` directory, the same lock Node takes, so Node and vm2d never both run the refresh monitor).

use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

pub trait Leadership: Send + Sync {
    fn is_leader(&self) -> bool;
}

/// Fixed answer (tests; or a runtime that already decided).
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

/// `flock(<project>/data, LOCK_EX | LOCK_NB)` held for the life of this value.
pub struct DataDirLock {
    _dir: File,
}

impl DataDirLock {
    /// `Ok(None)` when another process (Node or the other vm2d colour) is the leader.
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
