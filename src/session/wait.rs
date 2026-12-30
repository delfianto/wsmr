//! Readiness waiting: poll the activation environment or block on a pidfd.

use crate::error::{Error, Result};
use crate::filter;
use crate::sysd::dbus::SessionBus;
use std::collections::BTreeSet;
use std::thread::sleep;
use std::time::{Duration, Instant};

/// Wait timeout, from `$UWSM_WAIT_VARNAMES_TIMEOUT` (default 30s).
pub fn wait_timeout() -> Duration {
    let secs = std::env::var("UWSM_WAIT_VARNAMES_TIMEOUT")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n >= 1)
        .unwrap_or(30);
    Duration::from_secs(secs)
}

/// Post-appearance settle delay, from `$UWSM_WAIT_VARNAMES_SETTLETIME` (0.2s).
pub fn settle_time() -> Duration {
    let secs = std::env::var("UWSM_WAIT_VARNAMES_SETTLETIME")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|n| *n >= 0.0)
        .unwrap_or(0.2);
    Duration::from_secs_f64(secs)
}

/// Source of activation-environment variable names for [`waitenv_with`].
pub trait EnvVarProbe {
    /// Return the filtered set of variable names currently present.
    fn var_names(&self) -> Result<BTreeSet<String>>;
}

impl EnvVarProbe for SessionBus {
    fn var_names(&self) -> Result<BTreeSet<String>> {
        self.systemd_var_names()
    }
}

/// Wait until all `varnames` appear in the systemd activation environment.
pub fn waitenv(bus: &SessionBus, varnames: &[String], timeout: Duration) -> Result<()> {
    waitenv_with(bus, varnames, timeout)
}

/// Core of [`waitenv`], parameterized over [`EnvVarProbe`] with adaptive
/// polling backoff (20ms → 100ms → 250ms) so readiness is noticed promptly
/// right after compositor startup without busy-waiting on long timeouts.
pub fn waitenv_with(
    probe: &impl EnvVarProbe,
    varnames: &[String],
    timeout: Duration,
) -> Result<()> {
    let expected: BTreeSet<String> = varnames
        .iter()
        .filter(|n| filter::keep_name(n))
        .cloned()
        .collect();
    let start = Instant::now();
    loop {
        let have = probe.var_names()?;
        if expected.is_subset(&have) {
            return Ok(());
        }
        let elapsed = start.elapsed();
        if elapsed >= timeout {
            let missing: Vec<&String> = expected.difference(&have).collect();
            return Err(Error::Resolve(format!(
                "timed out waiting for activation-env variables: {}",
                missing
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        let step = if elapsed < Duration::from_secs(2) {
            Duration::from_millis(20)
        } else if elapsed < Duration::from_secs(10) {
            Duration::from_millis(100)
        } else {
            Duration::from_millis(250)
        };
        sleep(step.min(timeout.saturating_sub(elapsed)));
    }
}

/// Block until `pid` exits, via `pidfd_open(2)` + `poll(2)` (Linux only).
#[cfg(target_os = "linux")]
pub fn waitpid(pid: i32) -> Result<()> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    // pidfd_open itself would just fail with EINVAL on this, but a dedicated
    // check gives a clearer error and avoids the syscall entirely.
    if pid <= 0 {
        return Err(Error::InvalidArg(format!("invalid PID: {pid}")));
    }

    // SAFETY: pidfd_open is a thin syscall; -1 signals failure (checked below).
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        // process already gone is success
        if e.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        return Err(Error::io("pidfd_open", e));
    }
    // Owned so every exit below — including the EINTR-retry loop growing a
    // new return path later — closes it exactly once, automatically.
    // SAFETY: `fd` was just returned by a successful pidfd_open, so it's a
    // valid, currently-unowned, open file descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) };
    let mut pfd = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: poll on one valid fd (owned by `fd`, alive for this call);
        // blocks until the pid's pidfd is readable.
        let rc = unsafe { libc::poll(&mut pfd, 1, -1) };
        if rc >= 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EINTR) {
            continue; // interrupted by a signal, not a real failure — retry
        }
        return Err(Error::io("poll", e));
    }
}

/// Non-Linux stub: pidfd is Linux-only.
#[cfg(not(target_os = "linux"))]
pub fn waitpid(_pid: i32) -> Result<()> {
    Err(Error::todo("M3", "waitpid (pidfd is Linux-only)"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::with_env;

    #[test]
    fn wait_timeout_env_and_default() {
        with_env(&[("UWSM_WAIT_VARNAMES_TIMEOUT", None)], || {
            assert_eq!(wait_timeout(), Duration::from_secs(30));
        });
        with_env(&[("UWSM_WAIT_VARNAMES_TIMEOUT", Some("5"))], || {
            assert_eq!(wait_timeout(), Duration::from_secs(5));
        });
        // invalid / out-of-range → default
        with_env(&[("UWSM_WAIT_VARNAMES_TIMEOUT", Some("0"))], || {
            assert_eq!(wait_timeout(), Duration::from_secs(30));
        });
        with_env(&[("UWSM_WAIT_VARNAMES_TIMEOUT", Some("nope"))], || {
            assert_eq!(wait_timeout(), Duration::from_secs(30));
        });
    }

    #[test]
    fn settle_time_env_and_default() {
        with_env(&[("UWSM_WAIT_VARNAMES_SETTLETIME", None)], || {
            assert_eq!(settle_time(), Duration::from_secs_f64(0.2));
        });
        with_env(&[("UWSM_WAIT_VARNAMES_SETTLETIME", Some("0.5"))], || {
            assert_eq!(settle_time(), Duration::from_secs_f64(0.5));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn waitpid_dead_pid_is_ok() {
        // A PID that almost certainly doesn't exist → pidfd_open ESRCH → Ok.
        assert!(waitpid(2_000_000_000).is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn waitpid_rejects_non_positive_pids() {
        // Validated before the syscall, not left to a raw EINVAL.
        assert!(waitpid(0).is_err());
        assert!(waitpid(-1).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn waitpid_blocks_until_child_exits() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id() as i32;
        assert!(waitpid(pid).is_ok());
        let _ = child.wait();
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn waitpid_is_stub_off_linux() {
        assert!(waitpid(1).is_err());
    }

    struct FakeProbe {
        snapshots: Vec<Vec<&'static str>>,
        idx: std::cell::Cell<usize>,
    }

    impl EnvVarProbe for FakeProbe {
        fn var_names(&self) -> Result<BTreeSet<String>> {
            let i = self.idx.get();
            let next = (i + 1).min(self.snapshots.len() - 1);
            self.idx.set(next);
            Ok(self.snapshots[i].iter().map(|s| (*s).to_string()).collect())
        }
    }

    #[test]
    fn waitenv_with_succeeds_immediately_when_present() {
        let probe = FakeProbe {
            snapshots: vec![vec!["WAYLAND_DISPLAY", "DISPLAY"]],
            idx: std::cell::Cell::new(0),
        };
        waitenv_with(&probe, &["WAYLAND_DISPLAY".into()], Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn waitenv_with_polls_until_vars_appear() {
        let probe = FakeProbe {
            snapshots: vec![vec![], vec!["DISPLAY"], vec!["DISPLAY", "WAYLAND_DISPLAY"]],
            idx: std::cell::Cell::new(0),
        };
        let start = Instant::now();
        waitenv_with(
            &probe,
            &["WAYLAND_DISPLAY".into(), "DISPLAY".into()],
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(start.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn waitenv_with_timeout_names_missing_vars() {
        let probe = FakeProbe {
            snapshots: vec![vec!["WAYLAND_DISPLAY"]],
            idx: std::cell::Cell::new(0),
        };
        let err = waitenv_with(
            &probe,
            &[
                "WAYLAND_DISPLAY".into(),
                "HYPRLAND_INSTANCE_SIGNATURE".into(),
            ],
            Duration::from_millis(50),
        )
        .unwrap_err();
        assert!(err.to_string().contains("HYPRLAND_INSTANCE_SIGNATURE"));
    }
}
