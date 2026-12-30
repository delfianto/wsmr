//! Pure, read-only planning for unit generation and removal.
//!
//! Building a plan only stats and reads existing files plus the ownership
//! [`Manifest`] — it never creates, writes, renames, or deletes anything.
//! That split is what makes `--dry-run` strictly read-only and lets
//! generation validate the *complete* set of intended changes — including
//! refusing to touch anything wsmr doesn't verifiably own — before any file
//! is written.

use super::manifest::Manifest;
use super::templates::{self, DropinInput, RenderCtx};
use crate::error::{Error, Result};
use std::path::Path;

/// One file wsmr intends to create or update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedWrite {
    /// Path relative to the rung directory.
    pub relname: String,
    /// Full intended content.
    pub content: String,
    /// Prior content read during planning, carried forward so `apply_generate`
    /// can roll back without re-reading every file from disk.
    pub(super) previous: Option<String>,
}

/// One file wsmr intends to remove.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedRemove {
    /// Path relative to the rung directory.
    pub relname: String,
    /// Prior content read during planning, carried forward for rollback.
    pub(super) previous: Option<String>,
}

/// A destination wsmr wanted to touch but doesn't verifiably own, so the
/// touch is refused (writes) or skipped (removals).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    /// Path relative to the rung directory.
    pub relname: String,
    /// Human-readable reason, for diagnostics.
    pub reason: &'static str,
}

/// A pure plan for [`super::generate::apply_generate`].
#[derive(Debug)]
pub struct GenerationPlan {
    /// Files to create or update. Includes any reclaimed drop-ins (see
    /// [`Self::reclaimed`]) — those are ordinary writes once accepted.
    pub writes: Vec<PlannedWrite>,
    /// Now-unneeded drop-ins to remove (only ones wsmr verifiably owns).
    pub removes: Vec<PlannedRemove>,
    /// Destinations that block the whole plan until resolved.
    pub conflicts: Vec<Conflict>,
    /// Relative names of foreign drop-ins/tweaks that were folded into
    /// `writes` instead of `conflicts` because `reclaim_stale` was set (see
    /// [`plan_generate`]) — reported so a caller can tell the user what got
    /// silently adopted rather than just going quiet about it.
    pub reclaimed: Vec<String>,
    pub(super) manifest: Manifest,
}

impl GenerationPlan {
    /// Whether applying this plan would change anything on disk.
    pub fn is_empty(&self) -> bool {
        self.writes.is_empty() && self.removes.is_empty()
    }
}

/// A pure plan for [`super::generate::apply_removal`].
#[derive(Debug)]
pub struct RemovalPlan {
    /// Files to remove (all manifest-owned and content-verified).
    pub removes: Vec<PlannedRemove>,
    /// Tracked paths that failed ownership verification (drifted/tampered
    /// since wsmr wrote them) — never deleted, only reported.
    pub skipped: Vec<Conflict>,
    pub(super) manifest: Manifest,
}

/// Compute the full generation plan for `dropins` into `dir`: the static
/// graph, the fixed tweak drop-ins (written when `tweaks_enabled`, else
/// removed if wsmr owns them — see `templates::TWEAKS`), and this
/// compositor's `50_custom.conf` drop-ins. Read-only.
///
/// `reclaim_stale` controls what happens when a per-compositor drop-in or
/// tweak already exists but isn't verifiably wsmr's own: when `true`, it's
/// folded into `writes` (and named in `GenerationPlan::reclaimed`) instead of
/// blocking as a `Conflict`. Callers should only pass `true` once they've
/// independently confirmed (via systemd, not this file-only check) that no
/// session is currently active — see `session::start::run`, the only
/// production caller, which does exactly that before calling this. The
/// static graph units are never reclaimed regardless of this flag: they're
/// intentionally byte-identical shared infrastructure with uwsm (see
/// `plan_remove_all`'s docs), so a mismatch there is worth a hard stop no
/// matter what.
pub fn plan_generate(
    dir: &Path,
    ctx: &RenderCtx,
    dropins: &DropinInput,
    tweaks_enabled: bool,
    reclaim_stale: bool,
) -> Result<GenerationPlan> {
    let manifest = Manifest::load(dir)?;
    let mut plan = GenerationPlan {
        writes: Vec::new(),
        removes: Vec::new(),
        conflicts: Vec::new(),
        reclaimed: Vec::new(),
        manifest,
    };

    for unit in templates::GRAPH {
        let content = templates::render(unit.body, ctx);
        classify_write(dir, unit.name, content, &mut plan)?;
    }

    for tweak in templates::TWEAKS {
        let wanted = tweaks_enabled.then(|| templates::render(tweak.body, ctx));
        classify_dropin(dir, tweak.name, wanted, reclaim_stale, &mut plan)?;
    }

    let timeout_body = templates::timeout_dropin(&ctx.bin_name, dropins.wait_timeout_secs);
    for relname in TIMEOUT_DROPINS {
        classify_dropin(dir, relname, timeout_body.clone(), reclaim_stale, &mut plan)?;
    }

    let preloader = format!(
        "wayland-wm-env@{}.service.d/50_custom.conf",
        dropins.id_unit_string
    );
    let service = format!(
        "wayland-wm@{}.service.d/50_custom.conf",
        dropins.id_unit_string
    );
    classify_dropin(
        dir,
        &preloader,
        templates::preloader_dropin(dropins),
        reclaim_stale,
        &mut plan,
    )?;
    classify_dropin(
        dir,
        &service,
        templates::service_dropin(dropins),
        reclaim_stale,
        &mut plan,
    )?;

    Ok(plan)
}

fn classify_write(
    dir: &Path,
    relname: &str,
    content: String,
    plan: &mut GenerationPlan,
) -> Result<()> {
    let path = dir.join(relname);
    match std::fs::read_to_string(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            plan.writes.push(PlannedWrite {
                relname: relname.to_string(),
                content,
                previous: None,
            });
        }
        Err(e) => return Err(Error::io(&path, e)),
        Ok(existing) if existing == content => {
            // Already exactly right — nothing to do, and nothing to claim:
            // leave ownership as-is (see module docs on shared static units).
        }
        Ok(existing) => {
            if plan.manifest.verify(relname, &existing) {
                plan.writes.push(PlannedWrite {
                    relname: relname.to_string(),
                    content,
                    previous: Some(existing),
                });
            } else {
                plan.conflicts.push(Conflict {
                    relname: relname.to_string(),
                    reason: "existing file is not a wsmr-owned generation (unknown origin, or edited since wsmr wrote it)",
                });
            }
        }
    }
    Ok(())
}

fn classify_dropin(
    dir: &Path,
    relname: &str,
    wanted: Option<String>,
    reclaim_stale: bool,
    plan: &mut GenerationPlan,
) -> Result<()> {
    let path = dir.join(relname);
    let existing = match std::fs::read_to_string(&path) {
        Ok(s) => Some(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(Error::io(&path, e)),
    };
    match (existing, wanted) {
        (None, Some(content)) => plan.writes.push(PlannedWrite {
            relname: relname.to_string(),
            content,
            previous: None,
        }),
        (None, None) => {}
        (Some(existing), Some(content)) => {
            if existing == content {
                // no-op
            } else if plan.manifest.verify(relname, &existing) {
                plan.writes.push(PlannedWrite {
                    relname: relname.to_string(),
                    content,
                    previous: Some(existing),
                });
            } else if reclaim_stale {
                // Foreign content at a path only a session manager would ever
                // write (a per-compositor `50_custom.conf` or fixed tweak),
                // and the caller has already confirmed no session is
                // currently active. Most likely leftovers from a previous
                // uwsm/wsmr session that never got cleaned up — safe to
                // adopt rather than block on.
                plan.reclaimed.push(relname.to_string());
                plan.writes.push(PlannedWrite {
                    relname: relname.to_string(),
                    content,
                    previous: Some(existing),
                });
            } else {
                plan.conflicts.push(Conflict {
                    relname: relname.to_string(),
                    reason: "existing drop-in is not a wsmr-owned generation (unknown origin, or edited since wsmr wrote it)",
                });
            }
        }
        (Some(existing), None) => {
            if plan.manifest.verify(relname, &existing) {
                plan.removes.push(PlannedRemove {
                    relname: relname.to_string(),
                    previous: Some(existing),
                });
            }
            // Else: a foreign file occupies a path wsmr would otherwise
            // manage. It isn't ours to remove, so it's left alone and this
            // is not reported as a conflict — nothing is being overwritten.
        }
    }
    Ok(())
}

/// Compute a plan removing everything wsmr owns and tracks in `dir` using the
/// upstream-compatible `-r` mark filter: `marks: None` removes
/// everything removable; `Some(marks)` removes only entries whose mark (a
/// compositor id, or `"tweaks"`) is in the list, as determined by the internal
/// `mark_of` helper.
///
/// Only per-compositor `50_custom.conf` drop-ins and the fixed tweak
/// drop-ins are ever removed here. The static graph units
/// (`templates::GRAPH`) are deliberately excluded even if somehow present in
/// the manifest: they are byte-identical, shared infrastructure with uwsm, so
/// content alone can never distinguish "wsmr's copy" from "uwsm's copy" —
/// removing them is never safe to automate. (Upstream's `"generic"` mark,
/// which covers its shipped-static graph, therefore has nothing to match
/// here.)
pub fn plan_remove_all(dir: &Path, marks: Option<&[String]>) -> Result<RemovalPlan> {
    let manifest = Manifest::load(dir)?;
    let mut plan = RemovalPlan {
        removes: Vec::new(),
        skipped: Vec::new(),
        manifest,
    };

    let owned: Vec<String> = plan
        .manifest
        .tracked()
        .filter(|n| is_removable_dropin(n))
        .filter(|n| match marks {
            None => true,
            Some(ms) => mark_of(n).is_some_and(|m| ms.iter().any(|x| x == m)),
        })
        .map(String::from)
        .collect();

    for relname in owned {
        let path = dir.join(&relname);
        match std::fs::read_to_string(&path) {
            Ok(existing) => {
                if plan.manifest.verify(&relname, &existing) {
                    plan.removes.push(PlannedRemove {
                        relname,
                        previous: Some(existing),
                    });
                } else {
                    plan.skipped.push(Conflict {
                        relname,
                        reason: "tracked path no longer matches what wsmr wrote (drifted or tampered) — left in place",
                    });
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Already gone; still forget it so cleanup is idempotent.
                plan.removes.push(PlannedRemove {
                    relname,
                    previous: None,
                });
            }
            Err(e) => return Err(Error::io(&path, e)),
        }
    }
    Ok(plan)
}

const TIMEOUT_DROPINS: &[&str] = &[
    "wayland-wm@.service.d/50_timeout.conf",
    "wayland-session-waitenv.service.d/50_timeout.conf",
];

fn is_removable_dropin(relname: &str) -> bool {
    is_tweak(relname) || is_timeout_dropin(relname) || is_compositor_dropin(relname)
}

fn is_timeout_dropin(relname: &str) -> bool {
    TIMEOUT_DROPINS.contains(&relname)
}

fn is_tweak(relname: &str) -> bool {
    templates::TWEAKS.iter().any(|t| t.name == relname)
}

fn is_compositor_dropin(relname: &str) -> bool {
    relname.ends_with(".service.d/50_custom.conf")
        && (relname.starts_with("wayland-wm@") || relname.starts_with("wayland-wm-env@"))
}

/// The `-r` mark a tracked path belongs to: a compositor id for its
/// `50_custom.conf` drop-ins, `"tweaks"` for the fixed tweak drop-ins, or
/// `"generic"` for the `50_timeout.conf` drop-ins.
/// `None` for anything `plan_remove_all` wouldn't remove in the first place.
fn mark_of(relname: &str) -> Option<&str> {
    if is_tweak(relname) {
        return Some("tweaks");
    }
    if is_timeout_dropin(relname) {
        return Some("generic");
    }
    for prefix in ["wayland-wm-env@", "wayland-wm@"] {
        if let Some(id) = relname
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_suffix(".service.d/50_custom.conf"))
        {
            return Some(id);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    fn ctx() -> RenderCtx {
        RenderCtx {
            bin_name: "wsmr".into(),
            bin_path: "/usr/bin/wsmr".into(),
            waitpid_bin: "waitpid".into(),
        }
    }

    fn dropin_input() -> DropinInput {
        DropinInput {
            id: "sway".into(),
            id_unit_string: "sway".into(),
            bin_path: "/usr/bin/wsmr".into(),
            bin_name: "sway".into(),
            desktop_names: vec!["sway".into()],
            cmdline: vec!["/usr/bin/sway".into()],
            ..Default::default()
        }
    }

    #[test]
    fn plan_generate_never_touches_disk() {
        let td = TempDir::new("plan");
        let before: Vec<_> = std::fs::read_dir(td.path()).unwrap().collect();
        assert!(before.is_empty());

        let plan = plan_generate(td.path(), &ctx(), &dropin_input(), true, false).unwrap();
        assert!(plan.conflicts.is_empty());
        // graph + both dropins (the absolute cmdline in `dropin_input()`
        // triggers both the preloader's `-- %I <path>` override and the
        // service's hardcoded `ExecStart=`).
        assert_eq!(
            plan.writes.len(),
            templates::GRAPH.len() + templates::TWEAKS.len() + 2
        );

        let after: Vec<_> = std::fs::read_dir(td.path()).unwrap().collect();
        assert!(after.is_empty(), "plan_generate must not write anything");
    }

    #[test]
    fn absent_destination_plans_a_write() {
        let td = TempDir::new("plan");
        let plan = plan_generate(td.path(), &ctx(), &dropin_input(), true, false).unwrap();
        assert!(
            plan.writes
                .iter()
                .any(|w| w.relname == "wayland-wm@.service")
        );
    }

    #[test]
    fn foreign_existing_file_is_a_conflict_not_a_write() {
        let td = TempDir::new("plan");
        std::fs::write(
            td.path().join("wayland-wm@.service"),
            "# hand-written by someone else\n",
        )
        .unwrap();

        let plan = plan_generate(td.path(), &ctx(), &dropin_input(), true, false).unwrap();
        assert!(
            plan.conflicts
                .iter()
                .any(|c| c.relname == "wayland-wm@.service")
        );
        assert!(
            !plan
                .writes
                .iter()
                .any(|w| w.relname == "wayland-wm@.service")
        );
        // untouched
        assert_eq!(
            std::fs::read_to_string(td.path().join("wayland-wm@.service")).unwrap(),
            "# hand-written by someone else\n"
        );
    }

    #[test]
    fn reclaim_stale_adopts_a_foreign_dropin_instead_of_blocking() {
        let td = TempDir::new("plan");
        let relname = "wayland-wm@sway.service.d/50_custom.conf";
        std::fs::create_dir_all(td.path().join("wayland-wm@sway.service.d")).unwrap();
        std::fs::write(
            td.path().join(relname),
            "not ours, and no session is using it\n",
        )
        .unwrap();

        let plan = plan_generate(td.path(), &ctx(), &dropin_input(), true, true).unwrap();
        assert!(plan.conflicts.is_empty());
        assert!(plan.reclaimed.iter().any(|r| r == relname));
        assert!(plan.writes.iter().any(|w| w.relname == relname));
    }

    #[test]
    fn reclaim_stale_never_applies_to_the_static_graph() {
        let td = TempDir::new("plan");
        std::fs::write(
            td.path().join("wayland-wm@.service"),
            "# hand-written by someone else\n",
        )
        .unwrap();

        let plan = plan_generate(td.path(), &ctx(), &dropin_input(), true, true).unwrap();
        assert!(
            plan.conflicts
                .iter()
                .any(|c| c.relname == "wayland-wm@.service")
        );
        assert!(plan.reclaimed.is_empty());
    }

    #[test]
    fn wsmr_owned_file_may_be_updated() {
        let td = TempDir::new("plan");
        // Index 5 (`wayland-wm@.service`) embeds `@BIN_PATH@`, unlike the
        // static targets at the front of the array, so a `bin_path` change
        // actually changes its rendered content.
        let unit = &templates::GRAPH[5];
        let old_content = templates::render(unit.body, &ctx());
        std::fs::write(td.path().join(unit.name), &old_content).unwrap();
        let mut manifest = Manifest::default();
        manifest.record(unit.name, &old_content);
        manifest.save(td.path()).unwrap();

        // change the rendered content (different bin_path) so an update is needed
        let new_ctx = RenderCtx {
            bin_name: "wsmr".into(),
            bin_path: "/usr/local/bin/wsmr".into(),
            waitpid_bin: "waitpid".into(),
        };
        let plan = plan_generate(td.path(), &new_ctx, &dropin_input(), true, false).unwrap();
        assert!(plan.conflicts.is_empty());
        assert!(plan.writes.iter().any(|w| w.relname == unit.name));
    }

    #[test]
    fn tampered_manifest_entry_is_a_conflict() {
        let td = TempDir::new("plan");
        std::fs::write(
            td.path().join(templates::GRAPH[0].name),
            "not what the manifest says we wrote\n",
        )
        .unwrap();
        let mut manifest = Manifest::default();
        // manifest claims ownership, but the fingerprint won't match the disk content
        manifest.record(
            templates::GRAPH[0].name,
            "totally different original content\n",
        );
        manifest.save(td.path()).unwrap();

        let plan = plan_generate(td.path(), &ctx(), &dropin_input(), true, false).unwrap();
        assert!(
            plan.conflicts
                .iter()
                .any(|c| c.relname == templates::GRAPH[0].name)
        );
    }

    #[test]
    fn identical_foreign_content_is_left_alone_and_unclaimed() {
        let td = TempDir::new("plan");
        let content = templates::render(templates::GRAPH[0].body, &ctx());
        // simulate a file another tool wrote with byte-identical content, no manifest at all
        std::fs::write(td.path().join(templates::GRAPH[0].name), &content).unwrap();

        let plan = plan_generate(td.path(), &ctx(), &dropin_input(), true, false).unwrap();
        assert!(plan.conflicts.is_empty());
        assert!(
            !plan
                .writes
                .iter()
                .any(|w| w.relname == templates::GRAPH[0].name)
        );
    }

    #[test]
    fn foreign_file_at_a_managed_dropin_path_is_not_a_conflict_on_removal_plan() {
        let td = TempDir::new("plan");
        let relname = "wayland-wm@sway.service.d/50_custom.conf";
        std::fs::create_dir_all(td.path().join("wayland-wm@sway.service.d")).unwrap();
        std::fs::write(td.path().join(relname), "not ours\n").unwrap();

        // minimal input needs no drop-in -> wsmr would want to "clean up" this
        // path, but it doesn't own it, so it must be left untouched and not
        // reported as blocking.
        let minimal = DropinInput {
            id: "sway".into(),
            id_unit_string: "sway".into(),
            bin_path: "/usr/bin/wsmr".into(),
            bin_name: "sway".into(),
            desktop_names: vec!["sway".into()],
            cmdline: vec!["sway".into()],
            ..Default::default()
        };
        let plan = plan_generate(td.path(), &ctx(), &minimal, true, false).unwrap();
        assert!(plan.conflicts.is_empty());
        assert!(!plan.removes.iter().any(|r| r.relname == relname));
        assert_eq!(
            std::fs::read_to_string(td.path().join(relname)).unwrap(),
            "not ours\n"
        );
    }

    #[test]
    fn plan_remove_all_never_touches_disk_and_ignores_graph_units() {
        let td = TempDir::new("plan");
        let mut manifest = Manifest::default();
        manifest.record(templates::GRAPH[0].name, "x");
        manifest.record("wayland-wm@sway.service.d/50_custom.conf", "y");
        manifest.save(td.path()).unwrap();
        std::fs::write(td.path().join(templates::GRAPH[0].name), "x").unwrap();
        std::fs::create_dir_all(td.path().join("wayland-wm@sway.service.d")).unwrap();
        std::fs::write(
            td.path().join("wayland-wm@sway.service.d/50_custom.conf"),
            "y",
        )
        .unwrap();

        let before = std::fs::read_to_string(td.path().join(templates::GRAPH[0].name)).unwrap();
        let plan = plan_remove_all(td.path(), None).unwrap();
        assert_eq!(
            std::fs::read_to_string(td.path().join(templates::GRAPH[0].name)).unwrap(),
            before
        );
        assert!(
            !plan
                .removes
                .iter()
                .any(|r| r.relname == templates::GRAPH[0].name)
        );
        assert!(
            plan.removes
                .iter()
                .any(|r| r.relname == "wayland-wm@sway.service.d/50_custom.conf")
        );
    }

    #[test]
    fn plan_remove_all_skips_drifted_entries() {
        let td = TempDir::new("plan");
        let relname = "wayland-wm@sway.service.d/50_custom.conf";
        let mut manifest = Manifest::default();
        manifest.record(relname, "original\n");
        manifest.save(td.path()).unwrap();
        std::fs::create_dir_all(td.path().join("wayland-wm@sway.service.d")).unwrap();
        std::fs::write(td.path().join(relname), "edited by someone else\n").unwrap();

        let plan = plan_remove_all(td.path(), None).unwrap();
        assert!(plan.removes.is_empty());
        assert_eq!(plan.skipped.len(), 1);
        assert_eq!(plan.skipped[0].relname, relname);
    }

    #[test]
    fn timeout_dropins_generated_and_removable_by_generic_mark() {
        let td = TempDir::new("plan-timeout");
        let mut input = dropin_input();
        input.wait_timeout_secs = 45;
        let plan = plan_generate(td.path(), &ctx(), &input, true, false).unwrap();
        for rel in TIMEOUT_DROPINS {
            assert!(plan.writes.iter().any(|w| w.relname == *rel));
        }
        crate::units::generate::apply_generate(td.path(), plan).unwrap();

        let rem = plan_remove_all(td.path(), Some(&["generic".to_string()])).unwrap();
        assert_eq!(rem.removes.len(), 2);
        for rel in TIMEOUT_DROPINS {
            assert!(rem.removes.iter().any(|r| r.relname == *rel));
        }
    }
}
