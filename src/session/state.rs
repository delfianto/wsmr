//! The shared session-state files under `$XDG_RUNTIME_DIR/wsmr/`
//! (`env_pre`, `env_cleanup.list`, `generation`) and the single OS-backed
//! lock serializing every read-modify-write against them.
//!
//! `prepare-env`, `finalize`, the readiness watcher, and `cleanup-env` each
//! run as **separate processes** and can race on these files — this module
//! is the only place that touches them, so every caller gets the same
//! locking and generation-scoping for free rather than having to remember it
//! at each call site.
//!
//! **Locking.** The internal `lock` helper uses `std::fs::File::lock` — an OS-level advisory
//! lock (`flock(2)` on Unix) — so it has clean crash semantics for free: a
//! process that dies while holding it has the lock released by the kernel
//! when its file descriptor is closed, with no stale-lockfile cleanup
//! required. There's only ever one lock, so there's no ordering to get wrong.
//!
//! **Generations & invocation binding.** Every session gets a fresh random id,
//! minted by [`begin_generation`] and recorded alongside `env_pre` and the
//! unit's `$INVOCATION_ID` (when present). Cleanup-list entries carry the
//! generation id that requested them ([`crate::env::files::CleanupEntry`]), so
//! [`end_generation`] only ever acts on entries belonging to the generation
//! currently on record — a line left over by a different session can't be
//! picked up as this session's. Recording systemd's `$INVOCATION_ID` (shared
//! between `ExecStart=aux prepare-env` and `ExecStopPost=aux cleanup-env`)
//! also ensures a late `cleanup-env` from an old invocation becomes a safe
//! no-op if a newer session has already begun.

use crate::env::files::{self, CleanupEntry};
use crate::error::{Error, Result};
use crate::session::runtime_path;
use crate::sysd::dbus::StateOps;
use crate::util::fsutil;
use crate::varnames;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::PathBuf;

/// Held for the span of a critical section; the OS releases the underlying
/// advisory lock when this drops.
struct Lock(#[allow(dead_code)] File);

fn lock() -> Result<Lock> {
    let path = runtime_path("state.lock")?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| Error::io(&path, e))?;
    file.lock().map_err(|e| Error::io(&path, e))?;
    Ok(Lock(file))
}

fn generation_path() -> Result<PathBuf> {
    runtime_path("generation")
}
fn env_pre_path() -> Result<PathBuf> {
    runtime_path("env_pre")
}
fn cleanup_path() -> Result<PathBuf> {
    runtime_path("env_cleanup.list")
}

/// A fresh, unique-enough-in-practice generation id.
fn new_generation_id() -> String {
    crate::util::random_hex(8)
}

fn current_invocation_id() -> Option<String> {
    std::env::var("INVOCATION_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_whitespace))
}

fn read_generation_record(path: &PathBuf) -> Result<Option<(String, Option<String>)>> {
    match std::fs::read_to_string(path) {
        Ok(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let mut parts = trimmed.split_whitespace();
            let Some(id) = parts.next() else {
                return Ok(None);
            };
            let inv = parts.next().map(str::to_string);
            Ok(Some((id.to_string(), inv)))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io(path, e)),
    }
}

#[cfg(test)]
fn read_generation(path: &PathBuf) -> Result<Option<String>> {
    Ok(read_generation_record(path)?.map(|(id, _)| id))
}

/// Begin a fresh generation: resolve any abandoned prior generation's state
/// first (see module docs), then establish a new generation id, optional
/// `$INVOCATION_ID`, and `env_pre` snapshot with an empty cleanup list.
/// Returns the new generation id.
///
/// Called once by `prepare-env` at the start of a session.
pub fn begin_generation(bus: &impl StateOps, pre: &BTreeMap<String, String>) -> Result<String> {
    let _guard = lock()?;
    restore_and_clear_locked(bus)?;

    let id = new_generation_id();
    let gen_body = match current_invocation_id() {
        Some(inv) => format!("{id} {inv}\n"),
        None => format!("{id}\n"),
    };
    fsutil::atomic_write_path_with(&generation_path()?, &gen_body, fsutil::Durability::Volatile)?;
    files::save_env(&env_pre_path()?, pre, files::Sep::Nul)?;
    files::write_cleanup_entries(&cleanup_path()?, &BTreeSet::new())?;
    Ok(id)
}

/// Merge `names` into the cleanup list, tagged with whatever generation is
/// currently on record. Entries from other generations already in the file
/// are left untouched. Errors if no generation is currently established
/// (nothing to safely attribute the names to — see module docs).
pub fn append_cleanup(names: impl IntoIterator<Item = String>) -> Result<()> {
    let _guard = lock()?;
    let gen_path = generation_path()?;
    let Some((generation, _)) = read_generation_record(&gen_path)? else {
        return Err(Error::Resolve(
            "no active wsmr session generation; refusing to record cleanup state".into(),
        ));
    };

    let policy = varnames::VarPolicy::from_process_env();
    let path = cleanup_path()?;
    let mut entries = files::read_cleanup_entries(&path)?;
    let mut added = false;
    for name in names {
        if crate::filter::keep_name(&name)
            && !policy.never_cleanup.contains(&name)
            && entries.insert(CleanupEntry {
                generation: generation.clone(),
                name,
            })
        {
            added = true;
        }
    }
    if added {
        files::write_cleanup_entries(&path, &entries)?;
    }
    Ok(())
}

/// End the current generation: restore the pre-session activation
/// environment, unset whatever this generation's cleanup list (plus
/// `always_cleanup`, minus `never_cleanup`) still calls for, then remove the
/// state files. Called once by `cleanup-env`. If both the recorded and current
/// `$INVOCATION_ID` values are present and differ, this is a late cleanup from
/// a superseded invocation and returns `Ok(())` without touching state.
pub fn end_generation(bus: &impl StateOps) -> Result<()> {
    let _guard = lock()?;
    if let Some((_, Some(recorded_inv))) = read_generation_record(&generation_path()?)?
        && let Some(current_inv) = current_invocation_id()
        && recorded_inv != current_inv
    {
        return Ok(());
    }
    restore_and_clear_locked(bus)
}

/// Core of both [`begin_generation`]'s abandoned-state safety net and
/// [`end_generation`]: restore `env_pre` (if any) and unset whatever the
/// *current* generation's cleanup list calls for, then remove the state
/// files. Must be called with the lock already held. A no-op if no state is
/// currently on disk.
fn restore_and_clear_locked(bus: &impl StateOps) -> Result<()> {
    let gen_path = generation_path()?;
    let cleanup_p = cleanup_path()?;
    let pre_p = env_pre_path()?;

    if !gen_path.exists() && !cleanup_p.exists() && !pre_p.exists() {
        return Ok(());
    }

    let current = read_generation_record(&gen_path)?.map(|(id, _)| id);
    let listed: BTreeSet<String> = match &current {
        // Only ever act on entries tagged with the generation actually on
        // record — never on a stale/foreign generation's entries, and never
        // on anything if we can't identify the current generation at all.
        Some(g) => files::read_cleanup_entries(&cleanup_p)?
            .into_iter()
            .filter(|e| &e.generation == g)
            .map(|e| e.name)
            .collect(),
        None => BTreeSet::new(),
    };

    let env_pre = files::load_env(&pre_p)?;
    let pre_names: BTreeSet<String> = env_pre.keys().cloned().collect();
    let systemd_names = bus.systemd_var_names()?;

    let policy = varnames::VarPolicy::from_process_env();
    let mut to_unset = listed;
    for v in &policy.always_cleanup {
        to_unset.insert(v.clone());
    }
    to_unset.retain(|k| {
        !policy.never_cleanup.contains(k) && systemd_names.contains(k) && !pre_names.contains(k)
    });

    if !to_unset.is_empty() {
        bus.unset_systemd_vars(&to_unset.into_iter().collect::<Vec<_>>())?;
    }
    if !env_pre.is_empty() {
        bus.set_systemd_vars(&env_pre)?;
    }

    for f in [&cleanup_p, &pre_p, &gen_path] {
        let _ = std::fs::remove_file(f);
    }
    sweep_stray_prepare_vars();
    Ok(())
}

/// Remove any `vars_<mark>` files left behind by an interrupted
/// `prepare-env` run (see `prepare::run_loader`): normally written just
/// before the loader shell starts and removed right after it exits, but
/// orphaned forever if the process is killed while blocked waiting on that
/// shell — `Command::output()` blocks synchronously, so a `SIGKILL` there
/// never reaches the inline cleanup. Since a `vars_*` leak can only happen
/// alongside the generation it belongs to (`run_loader` always runs after
/// `begin_generation` has already written `generation`/`env_pre`), sweeping
/// it here — the same "resolve any abandoned prior state" point that
/// already handles those — closes the gap at its natural place. Best
/// effort: a missing/unreadable runtime dir is not an error here.
fn sweep_stray_prepare_vars() {
    let Ok(dir) = runtime_path("") else { return };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with("vars_") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::with_env;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn rt_dir() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("wsmr-state-{}-{}", std::process::id(), nanos))
    }

    #[test]
    fn append_cleanup_refuses_without_an_active_generation() {
        let rt = rt_dir();
        std::fs::create_dir_all(&rt).unwrap();
        with_env(&[("XDG_RUNTIME_DIR", Some(rt.to_str().unwrap()))], || {
            let err = append_cleanup(["FOO".to_string()]).unwrap_err();
            assert!(err.to_string().contains("no active"));
        });
        let _ = std::fs::remove_dir_all(&rt);
    }

    #[test]
    fn concurrent_appends_from_real_os_threads_lose_no_entries() {
        // Exercises the actual flock-based lock across genuine OS threads
        // (not just sequential calls): concurrent finalize/watcher-style
        // writers can't lose each other's cleanup entries.
        let rt = rt_dir();
        std::fs::create_dir_all(rt.join("wsmr")).unwrap();
        with_env(&[("XDG_RUNTIME_DIR", Some(rt.to_str().unwrap()))], || {
            fsutil::atomic_write_path(&generation_path().unwrap(), "concurrentgen0001\n").unwrap();

            let handles: Vec<_> = (0..24)
                .map(|i| std::thread::spawn(move || append_cleanup([format!("VAR_{i}")]).unwrap()))
                .collect();
            for h in handles {
                h.join().unwrap();
            }

            let entries = files::read_cleanup_entries(&cleanup_path().unwrap()).unwrap();
            assert_eq!(entries.len(), 24, "a concurrent append lost an entry");
            for i in 0..24 {
                assert!(entries.iter().any(|e| e.name == format!("VAR_{i}")));
            }
        });
        let _ = std::fs::remove_dir_all(&rt);
    }

    #[test]
    fn append_cleanup_tags_with_current_generation_and_preserves_others() {
        let rt = rt_dir();
        std::fs::create_dir_all(rt.join("wsmr")).unwrap();
        with_env(&[("XDG_RUNTIME_DIR", Some(rt.to_str().unwrap()))], || {
            // simulate a leftover entry from a different (older) generation
            let cleanup_p = cleanup_path().unwrap();
            let mut seed = BTreeSet::new();
            seed.insert(CleanupEntry {
                generation: "oldgen0000000000".into(),
                name: "STALE_VAR".into(),
            });
            files::write_cleanup_entries(&cleanup_p, &seed).unwrap();

            // establish "current" generation the way begin_generation would
            fsutil::atomic_write_path(&generation_path().unwrap(), "curgen0000000000\n").unwrap();

            append_cleanup(["NEW_VAR".to_string()]).unwrap();
            // appending the same name again must not duplicate it
            append_cleanup(["NEW_VAR".to_string()]).unwrap();

            let entries = files::read_cleanup_entries(&cleanup_p).unwrap();
            assert!(entries.contains(&CleanupEntry {
                generation: "curgen0000000000".into(),
                name: "NEW_VAR".into(),
            }));
            // the older generation's entry survives untouched
            assert!(entries.contains(&CleanupEntry {
                generation: "oldgen0000000000".into(),
                name: "STALE_VAR".into(),
            }));
            assert_eq!(entries.len(), 2);
        });
        let _ = std::fs::remove_dir_all(&rt);
    }

    #[test]
    fn append_cleanup_drops_invalid_names() {
        let rt = rt_dir();
        std::fs::create_dir_all(rt.join("wsmr")).unwrap();
        with_env(&[("XDG_RUNTIME_DIR", Some(rt.to_str().unwrap()))], || {
            fsutil::atomic_write_path(&generation_path().unwrap(), "gen0000000000000\n").unwrap();
            append_cleanup(["1BAD".to_string(), "OK".to_string()]).unwrap();
            let entries = files::read_cleanup_entries(&cleanup_path().unwrap()).unwrap();
            assert_eq!(entries.len(), 1);
            assert!(entries.iter().any(|e| e.name == "OK"));
        });
        let _ = std::fs::remove_dir_all(&rt);
    }

    #[test]
    fn read_generation_missing_file_is_none() {
        let rt = rt_dir();
        std::fs::create_dir_all(&rt).unwrap();
        assert_eq!(read_generation(&rt.join("nope")).unwrap(), None);
        let _ = std::fs::remove_dir_all(&rt);
    }

    #[test]
    fn read_generation_trims_and_rejects_empty() {
        let rt = rt_dir();
        std::fs::create_dir_all(&rt).unwrap();
        let p = rt.join("generation");
        std::fs::write(&p, "abc123\n").unwrap();
        assert_eq!(read_generation(&p).unwrap(), Some("abc123".to_string()));
        std::fs::write(&p, "\n").unwrap();
        assert_eq!(read_generation(&p).unwrap(), None);
        let _ = std::fs::remove_dir_all(&rt);
    }

    #[derive(Default)]
    struct FakeStateOps {
        systemd_vars: BTreeMap<String, String>,
        unset_fails: bool,
        set_calls: std::cell::RefCell<Vec<BTreeMap<String, String>>>,
        unset_calls: std::cell::RefCell<Vec<Vec<String>>>,
    }

    impl crate::sysd::dbus::StateOps for FakeStateOps {
        fn systemd_vars(&self) -> Result<BTreeMap<String, String>> {
            Ok(self.systemd_vars.clone())
        }
        fn set_systemd_vars(&self, vars: &BTreeMap<String, String>) -> Result<()> {
            self.set_calls.borrow_mut().push(vars.clone());
            Ok(())
        }
        fn unset_systemd_vars(&self, names: &[String]) -> Result<()> {
            self.unset_calls.borrow_mut().push(names.to_vec());
            if self.unset_fails {
                Err(Error::Resolve("fake unset failure".into()))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn end_generation_sweeps_a_stray_prepare_env_vars_file() {
        let rt = rt_dir();
        std::fs::create_dir_all(rt.join("wsmr")).unwrap();
        with_env(&[("XDG_RUNTIME_DIR", Some(rt.to_str().unwrap()))], || {
            fsutil::atomic_write_path(&generation_path().unwrap(), "gen1\n").unwrap();
            // Simulate prepare-env having been killed while blocked on its
            // loader shell: a vars_<mark> file left behind, never cleaned up
            // by the interrupted process's own inline `remove_file`.
            let stray = runtime_path("vars_deadbeefcafe").unwrap();
            std::fs::write(&stray, "mark=deadbeefcafe\n").unwrap();

            end_generation(&FakeStateOps::default()).unwrap();

            assert!(
                !stray.exists(),
                "stray vars_ file should be swept during abandoned-state resolution"
            );
        });
        let _ = std::fs::remove_dir_all(&rt);
    }

    #[test]
    fn end_generation_is_a_noop_when_nothing_is_on_disk() {
        let rt = rt_dir();
        std::fs::create_dir_all(&rt).unwrap();
        with_env(&[("XDG_RUNTIME_DIR", Some(rt.to_str().unwrap()))], || {
            let bus = FakeStateOps::default();
            end_generation(&bus).unwrap();
            assert!(bus.set_calls.borrow().is_empty());
            assert!(bus.unset_calls.borrow().is_empty());
        });
        let _ = std::fs::remove_dir_all(&rt);
    }

    #[test]
    fn end_generation_restores_pre_values_and_unsets_session_only_vars() {
        let rt = rt_dir();
        std::fs::create_dir_all(rt.join("wsmr")).unwrap();
        with_env(&[("XDG_RUNTIME_DIR", Some(rt.to_str().unwrap()))], || {
            fsutil::atomic_write_path(&generation_path().unwrap(), "gen1\n").unwrap();
            let mut pre = BTreeMap::new();
            pre.insert("PRESET".to_string(), "pre_value".to_string());
            files::save_env(&env_pre_path().unwrap(), &pre, files::Sep::Nul).unwrap();
            let mut cleanup = BTreeSet::new();
            cleanup.insert(CleanupEntry {
                generation: "gen1".into(),
                name: "SESSION_ONLY".into(),
            });
            files::write_cleanup_entries(&cleanup_path().unwrap(), &cleanup).unwrap();

            let mut live = BTreeMap::new();
            live.insert("PRESET".to_string(), "changed_by_session".to_string());
            live.insert("SESSION_ONLY".to_string(), "some_value".to_string());
            live.insert("UNRELATED".to_string(), "x".to_string());
            let bus = FakeStateOps {
                systemd_vars: live,
                ..Default::default()
            };

            end_generation(&bus).unwrap();

            let set_calls = bus.set_calls.borrow();
            assert_eq!(set_calls.len(), 1);
            assert_eq!(set_calls[0].get("PRESET"), Some(&"pre_value".to_string()));

            let unset_calls = bus.unset_calls.borrow();
            assert_eq!(unset_calls.len(), 1);
            assert!(unset_calls[0].contains(&"SESSION_ONLY".to_string()));
            // A var present before the session (PRESET) is restored, not
            // unset; an unrelated live var wsmr never tracked is left alone.
            assert!(!unset_calls[0].contains(&"PRESET".to_string()));
            assert!(!unset_calls[0].contains(&"UNRELATED".to_string()));

            assert!(!generation_path().unwrap().exists());
            assert!(!env_pre_path().unwrap().exists());
            assert!(!cleanup_path().unwrap().exists());
        });
        let _ = std::fs::remove_dir_all(&rt);
    }

    #[test]
    fn end_generation_fails_closed_and_leaves_state_files_on_a_bus_failure() {
        let rt = rt_dir();
        std::fs::create_dir_all(rt.join("wsmr")).unwrap();
        with_env(&[("XDG_RUNTIME_DIR", Some(rt.to_str().unwrap()))], || {
            fsutil::atomic_write_path(&generation_path().unwrap(), "gen1\n").unwrap();
            let mut cleanup = BTreeSet::new();
            cleanup.insert(CleanupEntry {
                generation: "gen1".into(),
                name: "SESSION_ONLY".into(),
            });
            files::write_cleanup_entries(&cleanup_path().unwrap(), &cleanup).unwrap();
            let mut live = BTreeMap::new();
            live.insert("SESSION_ONLY".to_string(), "some_value".to_string());
            let bus = FakeStateOps {
                systemd_vars: live,
                unset_fails: true,
                ..Default::default()
            };

            let err = end_generation(&bus).unwrap_err();
            assert!(err.to_string().contains("fake unset failure"));

            // Fail-closed: a failed bus call must leave the state files in
            // place so a later retry can still act on them, per the
            // module's own documented design -- not exercised by any prior
            // test.
            assert!(generation_path().unwrap().exists());
            assert!(cleanup_path().unwrap().exists());
        });
        let _ = std::fs::remove_dir_all(&rt);
    }

    #[test]
    fn begin_generation_resolves_an_abandoned_prior_generation_first() {
        let rt = rt_dir();
        std::fs::create_dir_all(rt.join("wsmr")).unwrap();
        with_env(&[("XDG_RUNTIME_DIR", Some(rt.to_str().unwrap()))], || {
            // Simulate an abandoned session: an old generation's files are
            // still on disk (no end_generation ever ran for it).
            fsutil::atomic_write_path(&generation_path().unwrap(), "oldgen\n").unwrap();
            let mut old_pre = BTreeMap::new();
            old_pre.insert("OLD_PRESET".to_string(), "old_value".to_string());
            files::save_env(&env_pre_path().unwrap(), &old_pre, files::Sep::Nul).unwrap();

            let mut live = BTreeMap::new();
            live.insert("OLD_PRESET".to_string(), "left_over".to_string());
            let bus = FakeStateOps {
                systemd_vars: live,
                ..Default::default()
            };

            let mut new_pre = BTreeMap::new();
            new_pre.insert("NEW_PRESET".to_string(), "new_value".to_string());
            let new_id = begin_generation(&bus, &new_pre).unwrap();

            assert_ne!(new_id, "oldgen");
            // The abandoned generation's own pre-session value was restored
            // before the new generation was established.
            let set_calls = bus.set_calls.borrow();
            assert!(
                set_calls
                    .iter()
                    .any(|c| c.get("OLD_PRESET") == Some(&"old_value".to_string()))
            );
            assert_eq!(
                read_generation(&generation_path().unwrap()).unwrap(),
                Some(new_id)
            );
        });
        let _ = std::fs::remove_dir_all(&rt);
    }

    #[test]
    fn end_generation_skips_superseded_invocation_id() {
        let rt = rt_dir();
        std::fs::create_dir_all(rt.join("wsmr")).unwrap();
        let bus = FakeStateOps {
            systemd_vars: BTreeMap::from([("SESSION_ONLY".into(), "1".into())]),
            ..Default::default()
        };
        with_env(
            &[
                ("XDG_RUNTIME_DIR", Some(rt.to_str().unwrap())),
                ("INVOCATION_ID", Some("new-inv-123")),
            ],
            || {
                begin_generation(&bus, &BTreeMap::new()).unwrap();
                append_cleanup(["SESSION_ONLY".to_string()]).unwrap();
            },
        );
        with_env(
            &[
                ("XDG_RUNTIME_DIR", Some(rt.to_str().unwrap())),
                ("INVOCATION_ID", Some("old-inv-000")),
            ],
            || {
                end_generation(&bus).unwrap();
                assert!(generation_path().unwrap().exists());
                assert!(bus.unset_calls.borrow().is_empty());
            },
        );
        with_env(
            &[
                ("XDG_RUNTIME_DIR", Some(rt.to_str().unwrap())),
                ("INVOCATION_ID", Some("new-inv-123")),
            ],
            || {
                end_generation(&bus).unwrap();
                assert!(!generation_path().unwrap().exists());
                assert_eq!(bus.unset_calls.borrow().len(), 1);
            },
        );
        let _ = std::fs::remove_dir_all(&rt);
    }
}
