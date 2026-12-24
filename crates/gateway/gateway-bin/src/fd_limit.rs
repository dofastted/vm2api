//! Open-file limit: raise it at boot and warn before it runs out.
//!
//! Running out does not fail loudly: license checks report `license_unconfigured`, slot relays
//! reject connections and the pool looks exhausted.

use std::time::Duration;

/// Warn once usage passes this share of the soft limit.
const WARN_PERCENT: u64 = 60;
const CHECK_EVERY: Duration = Duration::from_secs(60);

/// Raise the soft `RLIMIT_NOFILE` to the hard limit. Containers default to 1024 soft.
#[cfg(unix)]
pub fn raise_nofile_limit() -> std::io::Result<u64> {
    // SAFETY: `lim` is a valid out-pointer and `setrlimit` only reads it.
    unsafe {
        let mut lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if lim.rlim_cur < lim.rlim_max {
            lim.rlim_cur = lim.rlim_max;
            if libc::setrlimit(libc::RLIMIT_NOFILE, &lim) != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(lim.rlim_cur)
    }
}

fn is_high(open: u64, limit: u64) -> bool {
    open.saturating_mul(100) >= limit.saturating_mul(WARN_PERCENT)
}

/// Check `/proc/self/fd` every minute; `alert` receives `(open, limit)` while usage stays high,
/// at most once an hour. No-op where `/proc` is absent.
#[cfg(unix)]
pub fn spawn_fd_monitor(limit: u64, alert: impl Fn(u64, u64) + Send + 'static) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(CHECK_EVERY);
        let mut quiet_for = 0u32;
        loop {
            tick.tick().await;
            quiet_for = quiet_for.saturating_sub(1);
            let Ok(dir) = std::fs::read_dir("/proc/self/fd") else {
                continue;
            };
            let open = dir.count() as u64;
            if is_high(open, limit) {
                tracing::warn!(open, limit, "open file descriptors are close to the limit");
                if quiet_for == 0 {
                    quiet_for = 60;
                    alert(open, limit);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warns_from_sixty_percent() {
        assert!(!is_high(614, 1024 + 1));
        assert!(is_high(1014, 1024));
        assert!(is_high(60, 100));
        assert!(!is_high(59, 100));
    }

    #[cfg(unix)]
    #[test]
    fn raising_the_limit_is_idempotent() {
        let first = raise_nofile_limit().unwrap();
        assert_eq!(raise_nofile_limit().unwrap(), first);
    }
}
