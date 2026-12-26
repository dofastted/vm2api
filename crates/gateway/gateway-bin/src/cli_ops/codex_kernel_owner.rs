//! Hidden `kin-gateway codex-kernel-owner <socket> <config> <term_ms> <kill_ms>`: stop a detached
//! `kin-codex-kernel` through a verified pidfd, never through a recorded or peer-reported PID.
//!
//! Prints `{"ok": bool, "reason": string}` and exits 0 either way. A process is stopped only when
//! it is the single one that runs as this user, has the config path as a whole argument and holds
//! the listening socket, both before and after the pidfd was opened.

use serde_json::json;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const NAME: &str = "codex-kernel-owner";

/// `SO_ACCEPTCON` in the `Flags` column of `/proc/net/unix`: a listening socket.
const LISTENING_FLAGS: &str = "00010000";

pub fn run(args: &[String]) -> i32 {
    let outcome = match args {
        [socket, config, term_ms, kill_ms] => {
            match (term_ms.parse::<i64>(), kill_ms.parse::<i64>()) {
                (Ok(term_ms), Ok(kill_ms)) => stop_owner(socket, config, term_ms, kill_ms),
                _ => Err(io::ErrorKind::InvalidInput.into()),
            }
        }
        _ => Err(io::ErrorKind::InvalidInput.into()),
    };
    let reason = match outcome {
        Ok(reason) => reason.to_owned(),
        Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => "pidfd_unavailable".to_owned(),
        Err(e) => format!("{:?}", e.kind()),
    };
    println!("{}", json!({ "ok": reason == "exited", "reason": reason }));
    0
}

/// `"exited"`, `"unverified_kernel_owner"` or `"recycle_timeout"`. A step with a timeout of zero or
/// less sends nothing.
fn stop_owner(socket: &str, config: &str, term_ms: i64, kill_ms: i64) -> io::Result<&'static str> {
    let table = fs::read_to_string("/proc/net/unix")?;
    let links: HashSet<PathBuf> = listening_inodes(&table, socket)
        .into_iter()
        .map(|inode| PathBuf::from(format!("socket:[{inode}]")))
        .collect();
    // SAFETY: `getuid` cannot fail.
    let uid = unsafe { libc::getuid() };
    let mut owners = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let name = entry?.file_name();
        let Some(pid) = name
            .to_str()
            .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|n| n.parse::<libc::pid_t>().ok())
        else {
            continue;
        };
        let dir = Path::new("/proc").join(&name);
        let observe = || -> io::Result<Option<String>> {
            let started = start_time(&dir)?;
            Ok(owns(&dir, uid, &links, config.as_bytes())?.then_some(started))
        };
        match pin_owner(observe, || pidfd_open(pid)) {
            Ok(Some(handle)) => owners.push(handle),
            Ok(None) => {}
            Err(e) if process_gone_or_foreign(&e) => {}
            Err(e) => return Err(e),
        }
    }
    let [handle] = owners.as_slice() else {
        return Ok("unverified_kernel_owner");
    };
    for (signal, timeout_ms) in [(libc::SIGTERM, term_ms), (libc::SIGKILL, kill_ms)] {
        if timeout_ms <= 0 {
            continue;
        }
        match pidfd_send_signal(handle, signal) {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => return Ok("exited"),
            Err(e) => return Err(e),
        }
        if wait_exit(handle, Duration::from_millis(timeout_ms.unsigned_abs()))? {
            return Ok("exited");
        }
    }
    Ok("recycle_timeout")
}

/// The errors that only mean "not a candidate"; anything else fails the whole run.
fn process_gone_or_foreign(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
    ) || e.raw_os_error() == Some(libc::ESRCH)
}

/// Inodes of the listening sockets bound to exactly `socket`. Columns of `/proc/net/unix`:
/// `Num RefCount Protocol Flags Type St Inode Path`; the path is the rest of the line.
fn listening_inodes(table: &str, socket: &str) -> Vec<String> {
    table
        .lines()
        .filter_map(|line| {
            let mut rest = line;
            let mut row = [""; 7];
            for field in &mut row {
                rest = rest.trim_start();
                let end = rest.find(char::is_whitespace)?;
                (*field, rest) = rest.split_at(end);
            }
            let path = rest.trim_start();
            (!path.is_empty() && path == socket && row[3] == LISTENING_FLAGS)
                .then(|| row[6].to_owned())
        })
        .collect()
}

/// Field 22 of `/proc/<pid>/stat`. `comm` can contain spaces and parentheses, so count from the
/// final `)`.
fn start_time(proc_dir: &Path) -> io::Result<String> {
    let stat = fs::read_to_string(proc_dir.join("stat"))?;
    stat.rsplit_once(')')
        .and_then(|(_, tail)| tail.split_whitespace().nth(19))
        .map(str::to_owned)
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

fn owns(proc_dir: &Path, uid: u32, links: &HashSet<PathBuf>, config: &[u8]) -> io::Result<bool> {
    if fs::metadata(proc_dir)?.uid() != uid {
        return Ok(false);
    }
    let cmdline = fs::read(proc_dir.join("cmdline"))?;
    if !cmdline.split(|b| *b == 0).any(|arg| arg == config) {
        return Ok(false);
    }
    for fd in fs::read_dir(proc_dir.join("fd"))? {
        match fs::read_link(fd?.path()) {
            Ok(target) if links.contains(&target) => return Ok(true),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

/// Keep the handle only when the same process (same start time) owns the socket before and after
/// the handle was opened, so a recycled PID is never signalled.
fn pin_owner<H>(
    mut observe: impl FnMut() -> io::Result<Option<String>>,
    open: impl FnOnce() -> io::Result<H>,
) -> io::Result<Option<H>> {
    let Some(before) = observe()? else {
        return Ok(None);
    };
    let handle = open()?;
    Ok((observe()? == Some(before)).then_some(handle))
}

#[cfg(target_os = "linux")]
fn pidfd_open(pid: libc::pid_t) -> io::Result<OwnedFd> {
    use std::os::fd::FromRawFd as _;
    // SAFETY: `pidfd_open` takes two integers and returns a new descriptor or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor was just returned to us and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) })
}

#[cfg(target_os = "linux")]
fn pidfd_send_signal(handle: &OwnedFd, signal: libc::c_int) -> io::Result<()> {
    // SAFETY: a live pidfd, a signal number, no `siginfo_t` and no flags.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            handle.as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn pidfd_open(_pid: libc::pid_t) -> io::Result<OwnedFd> {
    Err(io::Error::from_raw_os_error(libc::ENOSYS))
}

#[cfg(not(target_os = "linux"))]
fn pidfd_send_signal(_handle: &OwnedFd, _signal: libc::c_int) -> io::Result<()> {
    Err(io::Error::from_raw_os_error(libc::ENOSYS))
}

/// A pidfd polls readable once its process has terminated.
fn wait_exit(handle: &OwnedFd, timeout: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let mut poll = libc::pollfd {
            fd: handle.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = libc::c_int::try_from(left.as_millis()).unwrap_or(libc::c_int::MAX);
        // SAFETY: one initialised `pollfd`.
        let ready = unsafe { libc::poll(&raw mut poll, 1, ms) };
        if ready >= 0 {
            return Ok(ready > 0);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicU32, Ordering};

    struct Fixture {
        root: PathBuf,
        socket: String,
        config: String,
        listener: UnixListener,
        children: Vec<Child>,
    }

    impl Fixture {
        fn new() -> Self {
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let root = std::env::temp_dir().join(format!(
                "vm2-owner-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&root).unwrap();
            let socket = root.join("k.sock");
            let config = root.join("config.json");
            fs::write(&config, "{}").unwrap();
            let listener = UnixListener::bind(&socket).unwrap();
            Self {
                socket: socket.to_string_lossy().into_owned(),
                config: config.to_string_lossy().into_owned(),
                root,
                listener,
                children: Vec::new(),
            }
        }

        /// One process with `config` in its arguments; `tail` never forks, so there is exactly one.
        fn spawn(&mut self, holds_socket: bool, ignore_term: bool) {
            let script = if ignore_term {
                r#"trap "" TERM; exec tail -f "$1""#
            } else {
                r#"exec tail -f "$1""#
            };
            let stdin = if holds_socket {
                Stdio::from(OwnedFd::from(self.listener.try_clone().unwrap()))
            } else {
                Stdio::null()
            };
            let _gate = crate::codex_supervisor::TEST_FORK_LISTENER_GATE.blocking_read();
            let child = Command::new("sh")
                .args(["-c", script, "sh", &self.config])
                .stdin(stdin)
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            // `sh` execs `tail` shortly after `spawn` returns; wait so the trap is already set.
            let cmdline = format!("/proc/{}/cmdline", child.id());
            let deadline = Instant::now() + Duration::from_secs(10);
            while !fs::read(&cmdline).unwrap().starts_with(b"tail\0") {
                assert!(Instant::now() < deadline, "tail did not start");
                std::thread::sleep(Duration::from_millis(10));
            }
            self.children.push(child);
        }

        fn stop(&self, term_ms: i64, kill_ms: i64) -> &'static str {
            stop_owner(&self.socket, &self.config, term_ms, kill_ms).unwrap()
        }

        fn alive(&mut self, i: usize) -> bool {
            self.children[i].try_wait().unwrap().is_none()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            for child in &mut self.children {
                let _ = child.kill();
                let _ = child.wait();
            }
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn only_listening_sockets_on_the_exact_path_count() {
        let table = "Num       RefCount Protocol Flags    Type St Inode Path\n\
            0000: 00000002 00000000 00010000 0001 01   101 /run/a b.sock\n\
            0000: 00000003 00000000 00000000 0001 03   102 /run/a b.sock\n\
            0000: 00000002 00000000 00010000 0001 01   103 /run/a b.sock.old\n\
            0000: 00000002 00000000 00010000 0001 01 45678 /run/a b.sock\n\
            0000: 00000002 00000000 00010000 0001 01   104\n";
        assert_eq!(listening_inodes(table, "/run/a b.sock"), ["101", "45678"]);
        assert!(listening_inodes(table, "").is_empty());
    }

    #[test]
    fn stops_the_single_verified_owner() {
        let mut fx = Fixture::new();
        fx.spawn(true, false);
        assert_eq!(fx.stop(10_000, 2_000), "exited");
        assert!(!fx.children[0].wait().unwrap().success());
    }

    #[test]
    fn leaves_processes_it_cannot_identify() {
        let mut fx = Fixture::new();
        // Right config, but does not hold the socket.
        fx.spawn(false, false);
        assert_eq!(fx.stop(1_000, 1_000), "unverified_kernel_owner");
        assert!(fx.alive(0));
        // Holds the socket, but the config argument only shares a prefix.
        fx.spawn(true, false);
        let other = &fx.config[..fx.config.len() - 1];
        assert_eq!(
            stop_owner(&fx.socket, other, 1_000, 1_000).unwrap(),
            "unverified_kernel_owner"
        );
        assert!(fx.alive(1));
        // Two owners: neither is signalled.
        fx.spawn(true, false);
        assert_eq!(fx.stop(1_000, 1_000), "unverified_kernel_owner");
        assert!(fx.alive(1) && fx.alive(2));
    }

    #[test]
    fn another_users_process_is_not_an_owner() {
        let mut fx = Fixture::new();
        fx.spawn(true, false);
        let table = fs::read_to_string("/proc/net/unix").unwrap();
        let links: HashSet<PathBuf> = listening_inodes(&table, &fx.socket)
            .into_iter()
            .map(|inode| PathBuf::from(format!("socket:[{inode}]")))
            .collect();
        let dir = PathBuf::from(format!("/proc/{}", fx.children[0].id()));
        let uid = fs::metadata(&dir).unwrap().uid();
        assert!(owns(&dir, uid, &links, fx.config.as_bytes()).unwrap());
        assert!(!owns(&dir, uid.wrapping_add(1), &links, fx.config.as_bytes()).unwrap());
    }

    #[test]
    fn escalates_to_kill_only_within_the_given_steps() {
        let mut fx = Fixture::new();
        fx.spawn(true, true);
        assert_eq!(fx.stop(200, 0), "recycle_timeout");
        assert!(fx.alive(0));
        assert_eq!(fx.stop(200, 10_000), "exited");
    }

    #[test]
    fn a_process_that_changed_while_being_pinned_is_dropped() {
        let pin = |second: Option<&str>| {
            let mut seen = [Some("100"), second].into_iter();
            pin_owner(
                move || Ok(seen.next().unwrap().map(str::to_owned)),
                || Ok(()),
            )
            .unwrap()
        };
        assert_eq!(pin(Some("100")), Some(()));
        assert_eq!(pin(Some("200")), None);
        assert_eq!(pin(None), None);
    }
}
