//! Hidden `kin-gateway official-cc-resident exec …`: keep the slot CLI attached after init hello.
//!
//! The arguments are those of `docker`, which runs on a new PTY as its controlling terminal so the
//! CLI stays in an interactive session. Output is drained and dropped; this exits with `docker`.
//! Ending this process closes the terminal, which hangs `docker` up.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};

pub fn run(args: &[String]) -> i32 {
    if args.first().map(String::as_str) != Some("exec") {
        return 2;
    }
    run_in_pty("docker", args).unwrap_or_else(|e| {
        eprintln!("official-cc-resident: {e}");
        1
    })
}

fn run_in_pty(program: &str, args: &[String]) -> io::Result<i32> {
    let (master, slave) = open_pty()?;
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    // SAFETY: `setsid` and `ioctl` are async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    // `cmd` still holds our copies of the terminal side; the read below only ends without them.
    drop(cmd);
    // Ends with EOF or `EIO` once the child's side is closed.
    let _ = io::copy(&mut File::from(master), &mut io::sink());
    Ok(child.wait()?.code().unwrap_or(1))
}

/// Master and slave of a new terminal, neither inherited across `exec`: a child holding the master
/// would never be hung up.
fn open_pty() -> io::Result<(OwnedFd, OwnedFd)> {
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: two out-parameters; name, termios and window size are optional.
    let rc = unsafe {
        libc::openpty(
            &raw mut master,
            &raw mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both descriptors were just opened and nothing else owns them.
    let pair = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    for fd in [&pair.0, &pair.1] {
        // SAFETY: setting a flag on a descriptor we own.
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(pair)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_anything_but_docker_exec() {
        assert_eq!(run(&[]), 2);
        assert_eq!(run(&["rm".to_owned(), "-f".to_owned()]), 2);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn child_gets_a_controlling_terminal_that_is_drained() {
        let _gate = crate::codex_supervisor::TEST_FORK_LISTENER_GATE.blocking_read();
        // More output than a terminal buffers, so it only finishes if somebody reads it. Exit 9 if
        // the master leaked into the child.
        let script = r#"[ -t 0 ] && [ -t 1 ] && [ -t 2 ] && : </dev/tty || exit 3
head -c 200000 /dev/zero
for fd in /proc/$$/fd/*; do case "$(readlink "$fd")" in *ptmx*) exit 9 ;; esac; done
exit 7"#;
        let code = run_in_pty("sh", &["-c".to_owned(), script.to_owned()]).unwrap();
        assert_eq!(code, 7);
    }
}
