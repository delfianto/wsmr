//! Terminal-emulator resolution and command assembly for `wsmr app -T` and
//! desktop entries with `Terminal=true`.
//!
//! The not-terminals neg-cache (a perf optimization) is intentionally omitted —
//! we just scan.

use crate::app::entry::DesktopEntry;
use crate::app::field::expand_str;
use crate::app::find;
use crate::comp::MainArg;
use crate::error::{Error, Result};
use crate::util::xdg;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Per-launch terminal options (mapped to the entry's `TerminalArg*` keys).
#[derive(Default)]
pub struct TermOpts {
    /// `--app-id` value.
    pub app_id: Option<String>,
    /// `--title` value.
    pub title: Option<String>,
    /// Working directory.
    pub dir: Option<String>,
    /// Keep the terminal open after the command exits.
    pub hold: bool,
}

/// Resolve a terminal emulator and assemble `(cmdline, exec_arg)`: the terminal
/// command (with options) and the argument used to pass a command to it.
pub fn resolve_terminal(opts: &TermOpts) -> Result<(Vec<String>, Vec<String>)> {
    let (entry, entry_id, action, default_execarg) = find_terminal_entry()?;
    let _ = entry_id;
    build_terminal_with_default(&entry, action.as_deref(), opts, default_execarg.as_deref())
}

/// Build the terminal cmdline + exec-arg from a resolved entry (pure; tested).
pub fn build_terminal(
    entry: &DesktopEntry,
    action: Option<&str>,
    opts: &TermOpts,
) -> Result<(Vec<String>, Vec<String>)> {
    build_terminal_with_default(entry, action, opts, None)
}

/// Same as [`build_terminal`], accepting an optional `/execarg_default` override
/// from `xdg-terminals.list` before falling back to `"-e"`.
pub fn build_terminal_with_default(
    entry: &DesktopEntry,
    action: Option<&str>,
    opts: &TermOpts,
    default_execarg: Option<&str>,
) -> Result<(Vec<String>, Vec<String>)> {
    let mut cmdline = entry.exec(action)?;

    let exec_arg_raw = first_key(
        entry,
        &[
            "TerminalArgExec",
            "X-TerminalArgExec",
            "ExecArg",
            "X-ExecArg",
        ],
    )
    .map(|s| expand_str(&s))
    .or_else(|| default_execarg.map(str::to_string))
    .unwrap_or_else(|| "-e".to_string());
    let exec_arg = if exec_arg_raw.is_empty() {
        Vec::new()
    } else {
        vec![exec_arg_raw]
    };

    if let Some(v) = &opts.app_id {
        append_opt(
            &mut cmdline,
            entry,
            &["TerminalArgAppId", "X-TerminalArgAppId"],
            v,
        );
    }
    if let Some(v) = &opts.title {
        append_opt(
            &mut cmdline,
            entry,
            &["TerminalArgTitle", "X-TerminalArgTitle"],
            v,
        );
    }
    if let Some(v) = &opts.dir {
        append_opt(
            &mut cmdline,
            entry,
            &["TerminalArgDir", "X-TerminalArgDir"],
            v,
        );
    }
    if opts.hold
        && let Some(h) = first_key(entry, &["TerminalArgHold", "X-TerminalArgHold"])
    {
        cmdline.push(h);
    }
    Ok((cmdline, exec_arg))
}

fn first_key(entry: &DesktopEntry, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| entry.get(k, None))
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn append_opt(cmdline: &mut Vec<String>, entry: &DesktopEntry, keys: &[&str], value: &str) {
    let Some(arg) = first_key(entry, keys) else {
        return;
    };
    match arg.strip_suffix('=') {
        Some(prefix) => cmdline.push(format!("{prefix}={value}")),
        None => {
            cmdline.push(arg);
            cmdline.push(value.to_string());
        }
    }
}

/// Find the preferred terminal emulator: honor the `xdg-terminals.list` files,
/// else scan `applications` for a `TerminalEmulator`. Returns
/// `(entry, entry_id, action, default_execarg)`.
pub fn find_terminal_entry() -> Result<(DesktopEntry, String, Option<String>, Option<String>)> {
    let lists = read_terminal_lists();

    if !lists.explicit.is_empty() {
        // Index once across the XDG applications hierarchy instead of walking
        // the directory tree per explicit terminal entry.
        let mut index: HashMap<String, PathBuf> = HashMap::new();
        for (id, path) in find::list("applications") {
            index.entry(id).or_insert(path);
        }
        for (id, action) in &lists.explicit {
            let Some(path) = index.get(id) else {
                continue;
            };
            let Ok(content) = std::fs::read_to_string(path) else {
                continue;
            };
            let Ok(e) = DesktopEntry::parse(&path.to_string_lossy(), &content) else {
                continue;
            };
            if is_terminal(&e) && e.check_basic(action.as_deref()).is_ok() {
                let dflt = lists.default_execargs.get(id).cloned();
                return Ok((e, id.clone(), action.clone(), dflt));
            }
        }
    }

    scan_for_terminal(&lists.excluded)
        .map(|(e, id)| {
            let dflt = lists.default_execargs.get(&id).cloned();
            (e, id, None, dflt)
        })
        .ok_or_else(|| Error::Resolve("could not find a terminal emulator".into()))
}

/// Scan `applications` for the first valid `TerminalEmulator`, consulting the
/// not-terminals neg-cache (path→mtime) to skip entries already known not to be
/// terminals without re-parsing them. Newly-rejected non-terminals are added and
/// the cache is persisted. Best-effort: scan/cache IO errors are swallowed.
fn scan_for_terminal(excluded: &HashSet<String>) -> Option<(DesktopEntry, String)> {
    let mut cache = load_not_terminals();
    let mut changed = false;
    let mut found = None;
    for (id, path) in find::list("applications") {
        if excluded.contains(&id) {
            continue;
        }
        let mtime = file_mtime(&path);
        if cache.get(&path) == Some(&mtime) {
            continue; // known not-a-terminal, unchanged → skip the parse
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(e) = DesktopEntry::parse(&path.to_string_lossy(), &content) else {
            continue;
        };
        let is_term = is_terminal(&e);
        if is_term && e.check_basic(None).is_ok() && e.check_showin().is_ok() {
            found = Some((e, id));
            break;
        }
        if !is_term {
            // only true non-terminals are cached; a terminal that's merely
            // invalid right now might become valid later.
            cache.insert(path, mtime);
            changed = true;
        }
    }
    if changed {
        save_not_terminals(&cache);
    }
    found
}

fn file_mtime(p: &Path) -> u64 {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn not_terminals_path() -> Option<PathBuf> {
    xdg::cache_home()
        .ok()
        .map(|d| d.join("wsmr").join("not-terminals.list"))
}

/// Load the neg-cache as `path → mtime(secs)`. Line format: `<mtime> <path>`.
fn load_not_terminals() -> HashMap<PathBuf, u64> {
    let mut m = HashMap::new();
    let Some(p) = not_terminals_path() else {
        return m;
    };
    let Ok(content) = std::fs::read_to_string(&p) else {
        return m;
    };
    for line in content.lines() {
        if let Some((mt, path)) = line.split_once(' ')
            && let Ok(mt) = mt.parse::<u64>()
        {
            m.insert(PathBuf::from(path), mt);
        }
    }
    m
}

fn save_not_terminals(cache: &HashMap<PathBuf, u64>) {
    let Some(p) = not_terminals_path() else {
        return;
    };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut out = String::new();
    for (path, mt) in cache {
        let ps = path.to_string_lossy();
        if ps.contains('\n') {
            continue; // can't round-trip a newline in this line format
        }
        out.push_str(&format!("{mt} {ps}\n"));
    }
    let _ = std::fs::write(&p, out);
}

fn is_terminal(e: &DesktopEntry) -> bool {
    e.categories().iter().any(|c| c == "TerminalEmulator")
}

struct TerminalLists {
    explicit: Vec<(String, Option<String>)>,
    excluded: HashSet<String>,
    default_execargs: HashMap<String, String>,
}

/// Read `<desktop>-xdg-terminals.list` + `xdg-terminals.list` from config dirs
/// and system `xdg-terminal-exec` data dirs. Returns the explicit preference
/// list, excluded ids, and `/execarg_default` overrides.
fn read_terminal_lists() -> TerminalLists {
    let mut explicit: Vec<(String, Option<String>)> = Vec::new();
    let mut excluded: HashSet<String> = HashSet::new();
    let mut protected: HashSet<String> = HashSet::new();
    let mut default_execargs: HashMap<String, String> = HashMap::new();

    let mut files: Vec<String> = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .filter(|s| !s.is_empty())
        .map(|d| format!("{d}-xdg-terminals.list"))
        .collect();
    files.push("xdg-terminals.list".to_string());

    let mut dirs = xdg::config_paths();
    let data_home = xdg::data_home();
    let home = std::env::var("HOME").ok().filter(|h| !h.is_empty());
    for d in xdg::data_dirs() {
        if d == data_home {
            continue;
        }
        if let Some(ref h) = home
            && d.starts_with(h)
        {
            continue;
        }
        dirs.push(d.join("xdg-terminal-exec"));
    }

    for dir in dirs {
        for f in &files {
            let Ok(content) = std::fs::read_to_string(dir.join(f)) else {
                continue;
            };
            parse_terminal_list(
                &content,
                &mut explicit,
                &mut excluded,
                &mut protected,
                &mut default_execargs,
            );
        }
    }
    TerminalLists {
        explicit,
        excluded,
        default_execargs,
    }
}

/// Apply one `xdg-terminals.list` file's lines to the running preference state.
/// `+id` protects/un-excludes, `-id` excludes, `/execarg_default:id:arg` sets a
/// fallback exec arg, and a bare `id` appends to the preference list.
fn parse_terminal_list(
    content: &str,
    explicit: &mut Vec<(String, Option<String>)>,
    excluded: &mut HashSet<String>,
    protected: &mut HashSet<String>,
    default_execargs: &mut HashMap<String, String>,
) {
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("/execarg_default:")
            && let Some((id_prefix, arg)) = rest.split_once(".desktop:")
        {
            let id = format!("{id_prefix}.desktop");
            default_execargs
                .entry(id)
                .or_insert_with(|| arg.to_string());
            continue;
        }
        let (fb, rest) = match line.strip_prefix('-') {
            Some(r) => (-1i8, r),
            None => match line.strip_prefix('+') {
                Some(r) => (1, r),
                None => (0, line),
            },
        };
        let (id, action) = parse_entry_ref(rest);
        let Some(id) = id else { continue };
        match fb {
            0 if !explicit.iter().any(|(i, a)| i == &id && a == &action) => {
                explicit.push((id, action));
            }
            -1 if action.is_none() && !protected.contains(&id) => {
                excluded.insert(id);
            }
            1 if action.is_none() => {
                protected.insert(id.clone());
                excluded.remove(&id);
            }
            _ => {}
        }
    }
}

fn parse_entry_ref(s: &str) -> (Option<String>, Option<String>) {
    match MainArg::parse(s) {
        Ok(m) if m.entry_id.is_some() && m.path.is_none() => (m.entry_id, m.entry_action),
        _ => (None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term_entry(extra: &str) -> DesktopEntry {
        let content = format!(
            "[Desktop Entry]\nType=Application\nName=Foot\nExec=foot\nCategories=TerminalEmulator;\n{extra}"
        );
        DesktopEntry::parse("/x/foot.desktop", &content).unwrap()
    }

    #[test]
    fn default_exec_arg_is_dash_e() {
        let e = term_entry("");
        let (cmd, exec_arg) = build_terminal(&e, None, &TermOpts::default()).unwrap();
        assert_eq!(cmd, vec!["foot"]);
        assert_eq!(exec_arg, vec!["-e"]);
    }

    #[test]
    fn options_appended_per_terminalarg_keys() {
        let e = term_entry(
            "TerminalArgExec=-e\nTerminalArgAppId=--app-id\nTerminalArgTitle=--title=\n",
        );
        let opts = TermOpts {
            app_id: Some("myapp".into()),
            title: Some("My Title".into()),
            ..Default::default()
        };
        let (cmd, exec_arg) = build_terminal(&e, None, &opts).unwrap();
        assert_eq!(cmd, vec!["foot", "--app-id", "myapp", "--title=My Title"]);
        assert_eq!(exec_arg, vec!["-e"]);
    }

    #[test]
    fn hold_flag() {
        let e = term_entry("TerminalArgHold=--hold\n");
        let opts = TermOpts {
            hold: true,
            ..Default::default()
        };
        let (cmd, _) = build_terminal(&e, None, &opts).unwrap();
        assert!(cmd.contains(&"--hold".to_string()));
    }

    #[test]
    fn custom_exec_arg() {
        let e = term_entry("TerminalArgExec=--command\n");
        let (_, exec_arg) = build_terminal(&e, None, &TermOpts::default()).unwrap();
        assert_eq!(exec_arg, vec!["--command"]);
        // empty key values are treated as absent → default "-e"
        let e = term_entry("TerminalArgExec=\nX-ExecArg=\n");
        let (_, exec_arg) = build_terminal(&e, None, &TermOpts::default()).unwrap();
        assert_eq!(exec_arg, vec!["-e"]);
    }

    #[test]
    fn dir_option_and_no_hold_key() {
        let e = term_entry("TerminalArgDir=--working-directory=\n");
        let opts = TermOpts {
            dir: Some("/tmp".into()),
            hold: true, // no TerminalArgHold key → nothing appended
            ..Default::default()
        };
        let (cmd, _) = build_terminal(&e, None, &opts).unwrap();
        assert!(cmd.contains(&"--working-directory=/tmp".to_string()));
    }

    #[test]
    fn is_terminal_checks_category() {
        assert!(is_terminal(&term_entry("")));
        let not = DesktopEntry::parse(
            "/x/x.desktop",
            "[Desktop Entry]\nExec=x\nCategories=Utility;\n",
        )
        .unwrap();
        assert!(!is_terminal(&not));
    }

    #[test]
    fn parse_list_fallback_prefixes() {
        let mut explicit = Vec::new();
        let mut excluded = HashSet::new();
        let mut protected = HashSet::new();
        let mut defaults = HashMap::new();
        parse_terminal_list(
            "# comment\n\nfoo.desktop\n-bar.desktop\nfoo.desktop\n/execarg_default:foo.desktop:--cmd\n",
            &mut explicit,
            &mut excluded,
            &mut protected,
            &mut defaults,
        );
        // bare id appended once (dup ignored); '-' excludes
        assert_eq!(explicit, vec![("foo.desktop".to_string(), None)]);
        assert!(excluded.contains("bar.desktop"));
        assert_eq!(
            defaults.get("foo.desktop").map(String::as_str),
            Some("--cmd")
        );

        // '+' protects so a later '-' cannot exclude it
        let mut explicit = Vec::new();
        let mut excluded = HashSet::new();
        let mut protected = HashSet::new();
        let mut defaults = HashMap::new();
        parse_terminal_list(
            "+keep.desktop\n-keep.desktop\n",
            &mut explicit,
            &mut excluded,
            &mut protected,
            &mut defaults,
        );
        assert!(protected.contains("keep.desktop"));
        assert!(!excluded.contains("keep.desktop"));
    }

    /// Isolating XDG env for terminal-discovery tests: `DATA_DIRS`/
    /// `CONFIG_DIRS` point at `testutil::NO_XDG_DIRS`, *not* `""` — an empty
    /// string is treated as unset and falls back to the host's real
    /// `/usr/share`, which is exactly what made these tests host-dependent:
    /// a real terminal on `/usr/share/applications` would otherwise be
    /// discovered and break the "no terminal" cases.
    fn isolated_term_env<'a>(
        root: &'a Path,
        cfg: &'a Path,
    ) -> [(&'static str, Option<&'a str>); 6] {
        [
            ("XDG_DATA_HOME", root.to_str()),
            ("XDG_DATA_DIRS", Some(crate::testutil::NO_XDG_DIRS)),
            ("XDG_CONFIG_HOME", cfg.to_str()),
            ("XDG_CONFIG_DIRS", Some(crate::testutil::NO_XDG_DIRS)),
            ("XDG_CACHE_HOME", root.to_str()),
            ("XDG_CURRENT_DESKTOP", Some("stub")),
        ]
    }

    #[test]
    fn find_terminal_entry_from_list_and_scan() {
        use crate::testutil::with_env;
        let root = std::env::temp_dir().join(format!("wsmr-term-{}", std::process::id()));
        let apps = root.join("applications");
        std::fs::create_dir_all(&apps).unwrap();
        // a terminal whose Exec is on PATH (`sh`) so check_basic passes
        std::fs::write(
            apps.join("myterm.desktop"),
            "[Desktop Entry]\nType=Application\nName=MyTerm\nExec=sh\nCategories=TerminalEmulator;\n",
        )
        .unwrap();
        // explicit preference file
        let cfg = root.join("config");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(cfg.join("xdg-terminals.list"), "myterm.desktop\n").unwrap();

        with_env(&isolated_term_env(&root, &cfg), || {
            let (e, id, action, _dflt) = find_terminal_entry().unwrap();
            assert!(is_terminal(&e));
            assert_eq!(id, "myterm.desktop");
            assert!(action.is_none());
        });

        // remove the list → falls back to category scan, still finds myterm
        std::fs::remove_file(cfg.join("xdg-terminals.list")).unwrap();
        with_env(&isolated_term_env(&root, &cfg), || {
            assert!(find_terminal_entry().is_ok())
        });

        // no terminals anywhere → error
        std::fs::remove_file(apps.join("myterm.desktop")).unwrap();
        with_env(&isolated_term_env(&root, &cfg), || {
            assert!(find_terminal_entry().is_err())
        });
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn neg_cache_records_non_terminals_and_finds_terminal() {
        use crate::testutil::with_env;
        let root = std::env::temp_dir().join(format!("wsmr-negcache-{}", std::process::id()));
        let apps = root.join("applications");
        std::fs::create_dir_all(&apps).unwrap();
        let env = isolated_term_env(&root, &root);

        // Phase 1: only a non-terminal present → no terminal found, and the scan
        // records it in the neg-cache (deterministic: nothing to break early on).
        std::fs::write(
            apps.join("editor.desktop"),
            "[Desktop Entry]\nType=Application\nExec=sh\nCategories=Utility;TextEditor;\n",
        )
        .unwrap();
        with_env(&env, || {
            assert!(find_terminal_entry().is_err());
            let cache = load_not_terminals();
            assert!(
                cache.keys().any(|p| p.ends_with("editor.desktop")),
                "editor.desktop should be cached as a non-terminal: {cache:?}"
            );
        });

        // Phase 2: add a real terminal → found; the cached non-terminal is skipped
        // (cache hit) and the terminal is never cached as a non-terminal.
        std::fs::write(
            apps.join("myterm.desktop"),
            "[Desktop Entry]\nType=Application\nName=MyTerm\nExec=sh\nCategories=TerminalEmulator;\n",
        )
        .unwrap();
        with_env(&env, || {
            assert!(find_terminal_entry().is_ok());
            let cache = load_not_terminals();
            assert!(cache.keys().any(|p| p.ends_with("editor.desktop")));
            assert!(
                !cache.keys().any(|p| p.ends_with("myterm.desktop")),
                "the terminal must not be cached as a non-terminal"
            );
        });
        let _ = std::fs::remove_dir_all(&root);
    }
}
