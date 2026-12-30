//! Export compositor variables and signal readiness.

use crate::error::{Error, Result};
use crate::filter;
use crate::session::state;
use crate::sysd::dbus::{SessionBus, UnitInfo};
use std::collections::BTreeMap;
use std::os::unix::process::CommandExt;
use std::process::Command;

/// Export `WAYLAND_DISPLAY`, `DISPLAY` and any `extra_vars` (either variable
/// names read from the current environment or `VAR=VALUE` assignments), record
/// them for cleanup, then `exec systemd-notify` to declare readiness. Returns
/// only on failure (success path replaces the process).
pub fn finalize(extra_vars: &[String]) -> Result<()> {
    if std::env::var("WAYLAND_DISPLAY")
        .map(|v| v.is_empty())
        .unwrap_or(true)
    {
        return Err(Error::Resolve(
            "WAYLAND_DISPLAY is not set — are we being run by a Wayland compositor?".into(),
        ));
    }

    let bus = SessionBus::connect()?;

    // Validate the compositor unit state BEFORE mutating env_cleanup.list or
    // the activation environment.
    let units = bus.list_units_by_patterns(&["active", "activating"], &["wayland-wm@*.service"])?;
    let (wm_unit, is_activating) = validate_finalize_units(&units)?;

    let export = collect_export_vars(extra_vars, |k| std::env::var(k).ok());

    // Record the cleanup obligation before exporting — see the matching
    // comment in `session::exec::readiness_watch` for why that order, not
    // the reverse, is the safe one.
    state::append_cleanup(export.keys().cloned())?;
    bus.set_systemd_vars(&export)?;

    // If the compositor unit is still activating, declare ready; otherwise just
    // narrow notification access (if it's still wide open).
    if is_activating {
        return Err(exec_systemd_notify(&["READY=1", "NOTIFYACCESS=exec"]));
    }
    if bus.service_notify_access(&wm_unit)? == "all" {
        return Err(exec_systemd_notify(&["NOTIFYACCESS=exec"]));
    }
    Ok(())
}

/// Validate active/activating `wayland-wm@*.service` units for `finalize`.
/// Returns `(unit_name, is_activating)`.
fn validate_finalize_units(units: &[UnitInfo]) -> Result<(String, bool)> {
    let first = units.first().ok_or_else(|| {
        Error::Resolve("no active or activating wayland-wm@*.service unit".into())
    })?;
    if let Some(act) = units.iter().find(|u| u.active_state == "activating") {
        if let Some(running) = units.iter().find(|u| u.active_state == "active")
            && running.name != act.name
        {
            return Err(Error::Resolve(format!(
                "unit conflict: {} is active while {} is activating",
                running.name, act.name
            )));
        }
        return Ok((act.name.clone(), true));
    }
    Ok((first.name.clone(), false))
}

/// Build the map of variables to export: always `WAYLAND_DISPLAY` and
/// `DISPLAY` from the environment, plus names or `KEY=VALUE` assignments from
/// `extra_vars`. Direct overrides of `WAYLAND_DISPLAY`/`DISPLAY` are refused
/// with a warning (matching upstream `uwsm`).
fn collect_export_vars(
    extra_vars: &[String],
    lookup: impl Fn(&str) -> Option<String>,
) -> BTreeMap<String, String> {
    let mut export: BTreeMap<String, String> = BTreeMap::new();
    for base in ["WAYLAND_DISPLAY", "DISPLAY"] {
        if let Some(val) = lookup(base) {
            export.insert(base.to_string(), val);
        }
    }
    for item in extra_vars {
        if let Some((k, v)) = item.split_once('=') {
            if !filter::keep_name(k) {
                continue;
            }
            if k == "WAYLAND_DISPLAY" || k == "DISPLAY" {
                eprintln!(
                    "wsmr: refusing to override {k} from arguments; reading from environment"
                );
                continue;
            }
            export.insert(k.to_string(), v.to_string());
        } else if filter::keep_name(item)
            && !export.contains_key(item)
            && let Some(val) = lookup(item)
        {
            export.insert(item.clone(), val);
        }
    }
    export
}

/// `exec systemd-notify <args>`. Only returns (an error) if exec fails.
fn exec_systemd_notify(args: &[&str]) -> Error {
    let mut cmd = Command::new("systemd-notify");
    cmd.args(args);
    crate::coverage::flush_before_exec();
    let err = cmd.exec();
    Error::io("systemd-notify", err)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(name: &str, state: &str) -> UnitInfo {
        let path = zbus::OwnedObjectPath::try_from("/").unwrap();
        UnitInfo {
            name: name.into(),
            description: String::new(),
            load_state: "loaded".into(),
            active_state: state.into(),
            sub_state: String::new(),
            following: String::new(),
            unit_path: path.clone(),
            job_id: 0,
            job_type: String::new(),
            job_path: path,
        }
    }

    #[test]
    fn collect_export_vars_supports_assignments_and_protects_displays() {
        let vars = vec![
            "XDG_CURRENT_DESKTOP".to_string(),
            "READY_FLAG=1".to_string(),
            "WAYLAND_DISPLAY=spoof".to_string(),
            "DISPLAY=:99".to_string(),
            "1BAD=x".to_string(),
        ];
        let got = collect_export_vars(&vars, |k| match k {
            "WAYLAND_DISPLAY" => Some("wayland-1".into()),
            "DISPLAY" => Some(":0".into()),
            "XDG_CURRENT_DESKTOP" => Some("Hyprland".into()),
            _ => None,
        });
        assert_eq!(
            got.get("WAYLAND_DISPLAY").map(String::as_str),
            Some("wayland-1")
        );
        assert_eq!(got.get("DISPLAY").map(String::as_str), Some(":0"));
        assert_eq!(
            got.get("XDG_CURRENT_DESKTOP").map(String::as_str),
            Some("Hyprland")
        );
        assert_eq!(got.get("READY_FLAG").map(String::as_str), Some("1"));
        assert!(!got.contains_key("1BAD"));
    }

    #[test]
    fn validate_finalize_units_handles_empty_activating_and_conflict() {
        assert!(validate_finalize_units(&[]).is_err());
        assert_eq!(
            validate_finalize_units(&[unit("wayland-wm@sway.service", "activating")]).unwrap(),
            ("wayland-wm@sway.service".into(), true)
        );
        assert_eq!(
            validate_finalize_units(&[unit("wayland-wm@sway.service", "active")]).unwrap(),
            ("wayland-wm@sway.service".into(), false)
        );
        assert!(
            validate_finalize_units(&[
                unit("wayland-wm@sway.service", "active"),
                unit("wayland-wm@niri.service", "activating"),
            ])
            .is_err()
        );
    }
}
