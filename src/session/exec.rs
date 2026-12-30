//! Spawn the readiness watcher, then replace the helper with the compositor.
//!
//! uwsm forks + double-forks the watcher. We **spawn** it instead: zbus's
//! async-io reactor thread does not survive `fork()`, so a forked watcher's
//! D-Bus connection is dead and never sends `READY=1` (found via the Tier-B
//! integration test). A freshly spawned `wsmr aux readiness <id>` process gets a
//! clean address space + its own reactor, and — being started before the
//! compositor exec — lives in the same service cgroup, so its `systemd-notify`
//! is accepted under `NotifyAccess=all`.

use crate::comp::CompGlobals;
use crate::error::{Error, Result};
use crate::filter;
use crate::session::{state, wait};
use crate::sysd::dbus::SessionBus;
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::{Duration, Instant};

/// Spawn the readiness watcher, then exec the compositor (replacing this
/// process).
pub fn aux_exec(comp: &CompGlobals) -> Result<()> {
    let self_exe = std::env::current_exe().map_err(|e| Error::io("current_exe", e))?;
    // independent child in our cgroup; inherits $NOTIFY_SOCKET for systemd-notify
    Command::new(&self_exe)
        .args(["aux", "readiness", &comp.id])
        .spawn()
        .map_err(|e| Error::io("spawn readiness watcher", e))?;
    exec_compositor(&comp.cmdline)
}

/// The readiness watcher (`aux readiness <id>`): snapshot the activation env,
/// wait for the expected vars (stopping early if the compositor unit is no
/// longer activating and has exited), sync any delta to classic `dbus-daemon`
/// only, and `exec systemd-notify` only if the unit is still activating.
pub fn readiness_watch(comp: &CompGlobals) -> Result<()> {
    let bus = SessionBus::connect()?;
    let env_pre = bus.systemd_vars()?;
    let unit = format!("wayland-wm@{}.service", comp.id_unit_string);

    let timeout = bus
        .service_timeout_start_usec(&unit)
        .ok()
        .map(Duration::from_micros)
        .unwrap_or_else(wait::wait_timeout);

    let mut vars = vec!["WAYLAND_DISPLAY".to_string()];
    vars.extend(
        std::env::var("UWSM_WAIT_VARNAMES")
            .unwrap_or_default()
            .split_whitespace()
            .map(String::from),
    );
    if !wait_for_vars_or_exit(&bus, &unit, &vars, timeout)? {
        return Ok(());
    }
    std::thread::sleep(wait::settle_time());

    // sync env delta to classic dbus-daemon (no-op under dbus-broker) + cleanup list
    let env_post = bus.systemd_vars()?;
    let mut delta: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in &env_post {
        if env_pre.get(k) != Some(v) {
            delta.insert(k.clone(), v.clone());
        }
    }
    if !delta.is_empty() {
        // Record the cleanup obligation *before* syncing: if recording failed
        // after syncing instead, the variable would be live with no cleanup
        // entry pointing at it.
        state::append_cleanup(delta.keys().cloned())?;
        bus.sync_dbus_vars(&delta)?;
    }

    // Only declare readiness if the unit is still activating. If the compositor
    // (or `wsmr finalize`) already activated the unit, exit cleanly instead of
    // firing `systemd-notify` from a non-main child PID.
    let activating = bus.list_units_by_patterns(&["activating"], &[unit.as_str()])?;
    if !activating.is_empty() {
        return Err(exec_systemd_notify(&["READY=1", "NOTIFYACCESS=exec"]));
    }
    Ok(())
}

/// Wait until all expected vars appear in the activation env, returning `false`
/// (clean exit) if `unit` already stopped/failed before readiness.
fn wait_for_vars_or_exit(
    bus: &SessionBus,
    unit: &str,
    varnames: &[String],
    timeout: Duration,
) -> Result<bool> {
    let expected: BTreeSet<String> = varnames
        .iter()
        .filter(|n| filter::keep_name(n))
        .cloned()
        .collect();
    let start = Instant::now();
    loop {
        let have = bus.systemd_var_names()?;
        if expected.is_subset(&have) {
            return Ok(true);
        }
        let unit_state = bus
            .list_units_by_patterns(&[], &[unit])
            .ok()
            .and_then(|u| u.into_iter().next().map(|info| info.active_state));
        if matches!(
            unit_state.as_deref(),
            Some("inactive" | "deactivating" | "failed")
        ) {
            return Ok(false);
        }
        let elapsed = start.elapsed();
        if elapsed >= timeout {
            // If the unit already transitioned to active via sd_notify/finalize,
            // don't emit a bogus timeout error from the detached watcher.
            if unit_state.as_deref() == Some("active") {
                return Ok(false);
            }
            let missing: Vec<&str> = expected.difference(&have).map(String::as_str).collect();
            return Err(Error::Resolve(format!(
                "timed out waiting for activation-env variables: {}",
                missing.join(", ")
            )));
        }
        let step = if elapsed < Duration::from_secs(2) {
            Duration::from_millis(20)
        } else if elapsed < Duration::from_secs(10) {
            Duration::from_millis(100)
        } else {
            Duration::from_millis(250)
        };
        std::thread::sleep(step.min(timeout.saturating_sub(elapsed)));
    }
}

fn exec_compositor(cmdline: &[String]) -> Result<()> {
    let prog = cmdline
        .first()
        .ok_or_else(|| Error::InvalidArg("empty compositor command line".into()))?;
    let mut cmd = Command::new(prog);
    cmd.args(&cmdline[1..]);
    crate::coverage::flush_before_exec();
    let err = cmd.exec();
    Err(Error::io(prog.clone(), err))
}

fn exec_systemd_notify(args: &[&str]) -> Error {
    let mut cmd = Command::new("systemd-notify");
    cmd.args(args);
    crate::coverage::flush_before_exec();
    let err = cmd.exec();
    Error::io("systemd-notify", err)
}
