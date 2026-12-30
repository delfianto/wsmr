//! Generate units, reject double starts, snapshot the login environment, and
//! replace the start process with the session anchor.

use crate::comp::CompGlobals;
use crate::env::files;
use crate::error::{Error, Result};
use crate::session::{helpers, runtime_path};
use crate::sysd::dbus::{SessionBus, SessionOps, SystemBus};
use crate::units::generate::{self, GenOutcome, Rung};
use crate::units::plan::{GenerationPlan, plan_generate};
use crate::units::templates::{DropinInput, RenderCtx};
use crate::varnames;
use std::collections::BTreeMap;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// System `graphical.target` gate, driven by `start -g`/`-G`. The abort gate
/// takes precedence when both apply; a negative value disables either gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GstGate {
    /// Don't check at all.
    Disabled,
    /// Wait up to this long; on timeout, warn and continue anyway.
    Warn(Duration),
    /// Wait up to this long; on timeout, refuse to start.
    Abort(Duration),
}

/// Flags controlling `start`.
pub struct StartOpts {
    /// Only (re)generate units, then exit.
    pub only_generate: bool,
    /// Dry run.
    pub dry_run: bool,
    /// Where to write unit files.
    pub rung: Rung,
    /// System `graphical.target` gate (skipped entirely for `only_generate`
    /// or `dry_run`, matching upstream).
    pub gst_gate: GstGate,
    /// Generate the fixed tweak drop-ins (`start -t`/`-T`).
    pub tweaks: bool,
    /// Absolute path to the wsmr executable (for generated `ExecStart=`).
    pub bin_path: String,
}

/// Run the start flow for `comp`.
///
/// Ordering is safety-critical: every read-only eligibility check — the
/// system-target gate, the double-start refusal, and computing the
/// generation plan — runs to completion *before* anything on disk or in the
/// systemd user manager is touched. A refusal (already active, or a plan
/// conflict) or `--dry-run` therefore never generates, writes, or reloads.
pub fn run(comp: &CompGlobals, opts: &StartOpts) -> Result<()> {
    // (1) optional system graphical.target gate (read-only). Skipped for
    // only-generate/dry-run, matching upstream — those
    // modes don't actually start anything, so gating them on system state
    // that has no bearing on what they do would just be noise.
    if !opts.only_generate && !opts.dry_run {
        gst_gate(opts.gst_gate)?;
    }

    let bus = SessionBus::connect()?;
    run_with(comp, opts, &bus)
}

/// The bus-parameterized core of [`run`], split out so the double-start
/// refusal and reload-failure branches are unit-testable against a fake
/// [`SessionOps`] instead of a live session bus.
fn run_with(comp: &CompGlobals, opts: &StartOpts, bus: &impl SessionOps) -> Result<()> {
    // (2) refuse double start (read-only) before generating or reloading
    // anything.
    refuse_if_active(crate::session::stop::is_active(bus)?)?;

    // (3) compute the generation plan (read-only: stats/reads existing files
    // and the ownership manifest, never writes).
    let dir = generate::rung_dir(opts.rung)?;
    let ctx = RenderCtx {
        bin_name: "wsmr".into(),
        bin_path: opts.bin_path.clone(),
        waitpid_bin: "waitpid".into(),
    };
    // Safe to reclaim stale foreign drop-ins here: `refuse_if_active` above
    // already confirmed (via systemd, not just this directory) that no
    // compositor or graphical session is currently running.
    let plan = plan_generate(
        &dir,
        &ctx,
        &build_dropins(comp, &opts.bin_path),
        opts.tweaks,
        true,
    )?;

    // Dry-run always reports the full plan — including any conflicts — before
    // any error is raised, so `--dry-run` is a strict superset of what a real
    // run would tell you, never less informative because it would have failed.
    if opts.dry_run {
        report_plan(&dir, &plan);
    }
    if !plan.conflicts.is_empty() {
        return Err(generate::conflict_error(&dir, &plan.conflicts));
    }
    if opts.dry_run {
        println!("Dry run: would start {}.", comp.id);
        return Ok(());
    }
    if !plan.reclaimed.is_empty() {
        crate::session::log_notice_to_journal(&format!(
            "wsmr: adopting {} stale unit override(s) left behind by another session (none is \
             currently active): {}",
            plan.reclaimed.len(),
            plan.reclaimed.join(", ")
        ));
    }

    // (4) apply the plan for real, then reload only if it actually changed
    // something.
    let outcome = generate::apply_generate(&dir, plan)?;
    if outcome.changed {
        bus.reload()?;
    }

    if opts.only_generate {
        report(&dir, &outcome);
        return Ok(());
    }

    // (5) bind the graphical session to our PID over D-Bus
    bus.start_bindpid(std::process::id())?;

    // (6) snapshot login environment for the preloader + units
    save_login_envs()?;

    // (7) become the session anchor: preserve real stdout/stderr on fd 3/4, then
    // replace ourselves with systemd-cat -> sh signal-handler.sh <envelope>
    let script = helpers::extract("signal-handler.sh")?;
    // SAFETY: duplicating our own already-open stdout/stderr fds to 3/4 (both
    // valid targets — plain integers, not file handles, so nothing else can
    // invalidate them between the two calls) so the shell handler can
    // message past systemd-cat (which captures fd 1/2 into the journal). A
    // failure means the *messaging* path breaks, not the session itself, but
    // it must still be reported rather than silently exec-ing into a signal
    // handler that can't talk to the user.
    unsafe {
        if libc::dup2(1, 3) < 0 {
            return Err(Error::io("dup2(1, 3)", std::io::Error::last_os_error()));
        }
        if libc::dup2(2, 4) < 0 {
            return Err(Error::io("dup2(2, 4)", std::io::Error::last_os_error()));
        }
    }
    let envelope = format!("wayland-session-envelope@{}.target", comp.id_unit_string);
    let silent = parse_silent_start(std::env::var("UWSM_SILENT_START").ok().as_deref());
    let mut cmd = Command::new("systemd-cat");
    if silent >= 1 {
        cmd.env("UWSM_SH_NO_STDOUT", "1");
    }
    cmd.args([
        "--identifier=wsmr",
        "--stderr-priority=err",
        "--",
        "/bin/sh",
    ])
    .arg(&script)
    .arg(&envelope);
    crate::coverage::flush_before_exec();
    let err = cmd.exec();
    Err(Error::io("systemd-cat", err))
}

/// Parse `$UWSM_SILENT_START` matching upstream `uwsm`: `0` (normal), `1`
/// (suppress stdout), `>= 2` (also suppress non-fatal warnings). Invalid or
/// absent values fall back to `0`.
fn parse_silent_start(raw: Option<&str>) -> i64 {
    let Some(s) = raw else {
        return 0;
    };
    if let Ok(n) = s.parse::<i64>() {
        return n.max(0);
    }
    match s.to_ascii_lowercase().as_str() {
        "" | "no" | "false" | "n" => 0,
        "yes" | "true" | "y" => 1,
        _ => {
            eprintln!("wsmr: invalid UWSM_SILENT_START value {s:?} ignored, using 0.");
            0
        }
    }
}

/// Wait on the system `graphical.target` per `gate`, warning-and-continuing
/// or aborting on timeout as configured. A no-op for [`GstGate::Disabled`].
fn gst_gate(gate: GstGate) -> Result<()> {
    let (timeout, abort) = match gate {
        GstGate::Disabled => return Ok(()),
        GstGate::Warn(t) => (t, false),
        GstGate::Abort(t) => (t, true),
    };
    let sysbus = SystemBus::connect()?;
    if sysbus.wait_for_unit("graphical.target", &["active", "activating"], timeout)? {
        return Ok(());
    }
    if abort {
        return Err(Error::Resolve(
            "system has not reached graphical.target; aborting".into(),
        ));
    }
    let silent = parse_silent_start(std::env::var("UWSM_SILENT_START").ok().as_deref());
    if silent < 2 {
        let msg = "wsmr: system has not reached graphical.target. It might be a good idea to check the \
                   default system target, or screen for this with \"wsmr check may-start\". Continuing in \
                   5 seconds...";
        eprintln!("{msg}");
        crate::session::log_notice_to_journal(msg);
        std::thread::sleep(Duration::from_secs(5));
    }
    Ok(())
}

/// Pure refusal check, split out from [`run`] so it's unit-testable without a
/// live session bus: `already_active` is whatever the caller determined by
/// querying systemd (see [`crate::session::stop::is_active`]).
fn refuse_if_active(already_active: bool) -> Result<()> {
    if already_active {
        return Err(Error::Resolve(
            "a compositor or graphical session is already active".into(),
        ));
    }
    Ok(())
}

fn report_plan(dir: &Path, plan: &GenerationPlan) {
    println!("Dry run: units in {}", dir.display());
    if plan.is_empty() && plan.conflicts.is_empty() {
        println!("  (unchanged)");
        return;
    }
    for w in &plan.writes {
        if plan.reclaimed.iter().any(|r| r == &w.relname) {
            println!(
                "  ~ {} (reclaiming a stale foreign copy \u{2014} no session is active)",
                w.relname
            );
        } else {
            println!("  + {}", w.relname);
        }
    }
    for r in &plan.removes {
        println!("  - {}", r.relname);
    }
    for c in &plan.conflicts {
        println!("  ! {} (blocked \u{2014} {})", c.relname, c.reason);
    }
    if !plan.conflicts.is_empty() {
        println!("  would refuse: paths above are not verifiably owned by wsmr");
    } else if !plan.is_empty() {
        println!("  (would reload the systemd user manager)");
    }
}

fn build_dropins(comp: &CompGlobals, bin_path: &str) -> DropinInput {
    DropinInput {
        id: comp.id.clone(),
        id_unit_string: comp.id_unit_string.clone(),
        bin_path: bin_path.to_string(),
        bin_name: comp.bin_name.clone(),
        name: comp.name.clone(),
        description: comp.description.clone(),
        desktop_names: comp.desktop_names.clone(),
        cli_desktop_names: comp.cli_desktop_names.clone(),
        cli_desktop_names_exclusive: comp.cli_desktop_names_exclusive,
        cmdline: comp.cmdline.clone(),
        cli_args: comp.cmdline.iter().skip(1).cloned().collect(),
        wait_timeout_secs: crate::session::wait::wait_timeout().as_secs(),
    }
}

fn save_login_envs() -> Result<()> {
    let environ: BTreeMap<String, String> = std::env::vars().collect();
    files::save_env(&runtime_path("env_login")?, &environ, files::Sep::Nul)?;
    let sess: BTreeMap<String, String> = varnames::SESSION_SPECIFIC
        .iter()
        .filter_map(|k| {
            std::env::var(*k)
                .ok()
                .filter(|v| !v.is_empty())
                .map(|v| ((*k).to_string(), v))
        })
        .collect();
    files::save_env(
        &runtime_path("env_session.conf")?,
        &sess,
        files::Sep::Newline,
    )
}

fn report(dir: &Path, outcome: &GenOutcome) {
    println!("Generated units in {}", dir.display());
    if outcome.changed {
        for w in &outcome.written {
            println!("  + {w}");
        }
        for r in &outcome.removed {
            println!("  - {r}");
        }
    } else {
        println!("  (unchanged)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_silent_start_cases() {
        assert_eq!(parse_silent_start(None), 0);
        assert_eq!(parse_silent_start(Some("")), 0);
        assert_eq!(parse_silent_start(Some("0")), 0);
        assert_eq!(parse_silent_start(Some("1")), 1);
        assert_eq!(parse_silent_start(Some("2")), 2);
        assert_eq!(parse_silent_start(Some("true")), 1);
        assert_eq!(parse_silent_start(Some("false")), 0);
        assert_eq!(parse_silent_start(Some("-3")), 0);
        assert_eq!(parse_silent_start(Some("bogus")), 0);
    }

    #[test]
    fn refuse_if_active_blocks_only_when_active() {
        assert!(refuse_if_active(false).is_ok());
        let err = refuse_if_active(true).unwrap_err();
        assert!(err.to_string().contains("already active"));
    }

    struct FakeBus {
        active: bool,
        reload_fails: bool,
        bindpid_fails: bool,
    }

    impl crate::sysd::dbus::SessionOps for FakeBus {
        fn list_units_by_patterns(
            &self,
            _states: &[&str],
            _patterns: &[&str],
        ) -> Result<Vec<crate::sysd::dbus::UnitInfo>> {
            if !self.active {
                return Ok(Vec::new());
            }
            let path = zbus::OwnedObjectPath::try_from("/").unwrap();
            Ok(vec![crate::sysd::dbus::UnitInfo {
                name: "wayland-wm@hyprland.desktop.service".into(),
                description: String::new(),
                load_state: "loaded".into(),
                active_state: "active".into(),
                sub_state: "running".into(),
                following: String::new(),
                unit_path: path.clone(),
                job_id: 0,
                job_type: String::new(),
                job_path: path,
            }])
        }

        fn reload(&self) -> Result<()> {
            if self.reload_fails {
                Err(Error::Resolve("fake reload failure".into()))
            } else {
                Ok(())
            }
        }

        fn start_bindpid(&self, _pid: u32) -> Result<()> {
            if self.bindpid_fails {
                Err(Error::Resolve("fake bindpid failure".into()))
            } else {
                Ok(())
            }
        }
    }

    use crate::testutil::TempDir;

    fn minimal_comp() -> CompGlobals {
        CompGlobals {
            cmdline: vec!["/usr/bin/sway".into()],
            id: "sway".into(),
            id_unit_string: "sway".into(),
            bin_name: "sway".into(),
            bin_id: "sway".into(),
            desktop_names: vec!["sway".into()],
            name: None,
            description: None,
            cli_desktop_names: vec!["sway".into()],
            cli_desktop_names_exclusive: true,
        }
    }

    fn minimal_opts() -> StartOpts {
        StartOpts {
            only_generate: false,
            dry_run: false,
            rung: crate::units::generate::Rung::Runtime,
            gst_gate: GstGate::Disabled,
            tweaks: true,
            bin_path: "/usr/bin/wsmr".into(),
        }
    }

    #[test]
    fn run_with_refuses_when_already_active_and_touches_nothing() {
        let td = TempDir::new("start");
        crate::testutil::with_env(
            &[("XDG_RUNTIME_DIR", Some(td.path().to_str().unwrap()))],
            || {
                let bus = FakeBus {
                    active: true,
                    reload_fails: false,
                    bindpid_fails: false,
                };
                let err = run_with(&minimal_comp(), &minimal_opts(), &bus).unwrap_err();
                assert!(err.to_string().contains("already active"));
            },
        );
        // Refused before plan_generate ever ran, so nothing was written.
        let entries: Vec<_> = std::fs::read_dir(td.path()).unwrap().collect();
        assert!(entries.is_empty());
    }

    #[test]
    fn run_with_surfaces_reload_failure_after_a_coherent_generation() {
        let td = TempDir::new("start");
        crate::testutil::with_env(
            &[("XDG_RUNTIME_DIR", Some(td.path().to_str().unwrap()))],
            || {
                let bus = FakeBus {
                    active: false,
                    reload_fails: true,
                    bindpid_fails: false,
                };
                let err = run_with(&minimal_comp(), &minimal_opts(), &bus).unwrap_err();
                assert!(err.to_string().contains("fake reload failure"));
            },
        );
        // The on-disk generation completed (apply_generate ran to success)
        // before the reload call failed — fail-closed, not a mixed state:
        // the static graph and this compositor's drop-in are both present
        // and the manifest verifies them.
        let dir = td.path().join("systemd").join("user");
        assert!(dir.join("wayland-wm@.service").exists());
        let manifest = crate::units::manifest::Manifest::load(&dir).unwrap();
        let content = std::fs::read_to_string(dir.join("wayland-wm@.service")).unwrap();
        assert!(manifest.verify("wayland-wm@.service", &content));
    }

    #[test]
    fn run_with_surfaces_bindpid_failure() {
        let td = TempDir::new("start-bindpid");
        crate::testutil::with_env(
            &[("XDG_RUNTIME_DIR", Some(td.path().to_str().unwrap()))],
            || {
                let bus = FakeBus {
                    active: false,
                    reload_fails: false,
                    bindpid_fails: true,
                };
                let err = run_with(&minimal_comp(), &minimal_opts(), &bus).unwrap_err();
                assert!(err.to_string().contains("fake bindpid failure"));
            },
        );
    }

    #[test]
    fn build_dropins_maps_comp_fields() {
        let comp = CompGlobals {
            cmdline: vec!["/usr/bin/sway".into(), "--unsupported-gpu".into()],
            id: "sway".into(),
            id_unit_string: "sway".into(),
            bin_name: "sway".into(),
            bin_id: "sway".into(),
            desktop_names: vec!["sway".into()],
            name: Some("Sway".into()),
            description: None,
            cli_desktop_names: vec!["sway".into()],
            cli_desktop_names_exclusive: true,
        };
        let d = build_dropins(&comp, "/usr/bin/wsmr");
        assert_eq!(d.id, "sway");
        assert_eq!(d.bin_path, "/usr/bin/wsmr");
        assert_eq!(d.cmdline, vec!["/usr/bin/sway", "--unsupported-gpu"]);
        assert_eq!(d.cli_args, vec!["--unsupported-gpu"]);
        assert_eq!(d.desktop_names, vec!["sway"]);
        // CLI -D/-e are threaded through verbatim (not approximated)
        assert_eq!(d.cli_desktop_names, vec!["sway"]);
        assert!(d.cli_desktop_names_exclusive);
    }
}
