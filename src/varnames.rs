//! Variable-name classification sets used by environment preparation.
//!
//! These drive which environment variables get exported to / scrubbed from the
//! systemd and D-Bus activation environments during session bootstrap and
//! teardown.

use std::collections::{BTreeMap, BTreeSet};

/// Resolved variable-name policy after applying optional
/// `UWSM_{ALWAYS,NEVER}_{EXPORT,CLEANUP}_VARNAMES` overrides (`+VAR`/`VAR` adds,
/// `-VAR` removes).
#[derive(Debug, Clone)]
pub struct VarPolicy {
    /// Variables force-exported even when unchanged.
    pub always_export: BTreeSet<String>,
    /// Variables never exported to the shared activation environment.
    pub never_export: BTreeSet<String>,
    /// Variables always unset during preparation.
    pub always_unset: BTreeSet<String>,
    /// Variables always removed on session stop.
    pub always_cleanup: BTreeSet<String>,
    /// Variables protected from cleanup on stop.
    pub never_cleanup: BTreeSet<String>,
}

impl VarPolicy {
    /// Build policy from an explicit environment snapshot (e.g. `env_post`).
    pub fn from_env_map(env: &BTreeMap<String, String>) -> Self {
        Self::from_lookup(|k| env.get(k).cloned())
    }

    /// Build policy from the current process environment.
    pub fn from_process_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let mut always_export = to_owned_set(always_export());
        let mut never_export = to_owned_set(never_export());
        let always_unset = to_owned_set(always_unset());
        let mut always_cleanup = to_owned_set(always_cleanup());
        let mut never_cleanup = to_owned_set(never_cleanup());

        apply_override(&mut always_export, lookup("UWSM_ALWAYS_EXPORT_VARNAMES"));
        apply_override(&mut never_export, lookup("UWSM_NEVER_EXPORT_VARNAMES"));
        apply_override(&mut always_cleanup, lookup("UWSM_ALWAYS_CLEANUP_VARNAMES"));
        apply_override(&mut never_cleanup, lookup("UWSM_NEVER_CLEANUP_VARNAMES"));

        // Session-specific identity vars must never leak to the shared
        // activation environment regardless of user overrides.
        for &v in SESSION_SPECIFIC {
            never_export.insert(v.to_string());
        }

        Self {
            always_export,
            never_export,
            always_unset,
            always_cleanup,
            never_cleanup,
        }
    }
}

fn to_owned_set(s: BTreeSet<&'static str>) -> BTreeSet<String> {
    s.into_iter().map(str::to_string).collect()
}

fn apply_override(set: &mut BTreeSet<String>, raw: Option<String>) {
    let Some(raw) = raw else {
        return;
    };
    for tok in raw.split_whitespace() {
        if let Some(name) = tok.strip_prefix('-') {
            if crate::filter::keep_name(name) {
                set.remove(name);
            }
        } else {
            let name = tok.strip_prefix('+').unwrap_or(tok);
            if crate::filter::keep_name(name) {
                set.insert(name.to_string());
            }
        }
    }
}

/// Highly login-session-bound vars. Never pushed to the *shared* activation
/// environment; instead delivered per-unit via `EnvironmentFile=` / `--setenv`.
pub const SESSION_SPECIFIC: &[&str] = &[
    "XDG_SEAT",
    "XDG_SEAT_PATH",
    "XDG_SESSION_ID",
    "XDG_SESSION_PATH",
    "XDG_VTNR",
];

/// Force-exported even when unchanged during environment preparation.
pub const ALWAYS_EXPORT: &[&str] = &[
    "PATH",
    "XDG_CURRENT_DESKTOP",
    "XDG_MENU_PREFIX",
    "XDG_SESSION_DESKTOP",
    "XDG_SESSION_CLASS",
    "XDG_SESSION_TYPE",
];

/// Never exported (shell noise + identity/socket vars). [`never_export`] unions
/// this with [`SESSION_SPECIFIC`].
const NEVER_EXPORT_BASE: &[&str] = &[
    "PWD",
    "LS_COLORS",
    "INVOCATION_ID",
    "SHLVL",
    "SHELL",
    "TERM",
    "COLORTERM",
    "TERM_SESSION_TYPE",
    "NOTIFY_SOCKET",
];

/// Always removed from the activation env during prep. [`always_unset`] unions
/// this with [`SESSION_SPECIFIC`].
const ALWAYS_UNSET_BASE: &[&str] = &["DISPLAY", "WAYLAND_DISPLAY"];

/// Always scrubbed on stop. [`always_cleanup`] unions this with
/// [`SESSION_SPECIFIC`].
const ALWAYS_CLEANUP_BASE: &[&str] = &[
    "DISPLAY",
    "LANG",
    "PATH",
    "WAYLAND_DISPLAY",
    "XCURSOR_SIZE",
    "XCURSOR_THEME",
    "XDG_CURRENT_DESKTOP",
    "XDG_MENU_PREFIX",
    "XDG_SESSION_DESKTOP",
    "XDG_SESSION_CLASS",
    "XDG_SESSION_TYPE",
    "NOTIFY_SOCKET",
];

/// Protected from cleanup (e.g. the SSH agent vars).
pub const NEVER_CLEANUP: &[&str] = &["SSH_AGENT_LAUNCHER", "SSH_AUTH_SOCK", "SSH_AGENT_PID"];

fn set_of(items: &[&'static str]) -> BTreeSet<&'static str> {
    items.iter().copied().collect()
}

fn union_session(base: &[&'static str]) -> BTreeSet<&'static str> {
    let mut s = set_of(base);
    s.extend(SESSION_SPECIFIC.iter().copied());
    s
}

/// `session_specific` set.
pub fn session_specific() -> BTreeSet<&'static str> {
    set_of(SESSION_SPECIFIC)
}

/// `always_export` set.
pub fn always_export() -> BTreeSet<&'static str> {
    set_of(ALWAYS_EXPORT)
}

/// `never_export` = base ∪ `session_specific`.
pub fn never_export() -> BTreeSet<&'static str> {
    union_session(NEVER_EXPORT_BASE)
}

/// `always_unset` = base ∪ `session_specific`.
pub fn always_unset() -> BTreeSet<&'static str> {
    union_session(ALWAYS_UNSET_BASE)
}

/// `always_cleanup` = base ∪ `session_specific`.
pub fn always_cleanup() -> BTreeSet<&'static str> {
    union_session(ALWAYS_CLEANUP_BASE)
}

/// `never_cleanup` set.
pub fn never_cleanup() -> BTreeSet<&'static str> {
    set_of(NEVER_CLEANUP)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_specific_members() {
        let s = session_specific();
        assert!(s.contains("XDG_VTNR"));
        assert!(s.contains("XDG_SESSION_ID"));
        assert_eq!(s.len(), 5);
    }

    #[test]
    fn never_export_includes_session_specific() {
        let s = never_export();
        assert!(s.contains("SHELL"));
        assert!(s.contains("NOTIFY_SOCKET"));
        // unioned in:
        assert!(s.contains("XDG_SEAT"));
    }

    #[test]
    fn always_unset_includes_session_specific() {
        let s = always_unset();
        assert!(s.contains("WAYLAND_DISPLAY"));
        assert!(s.contains("DISPLAY"));
        assert!(s.contains("XDG_VTNR"));
    }

    #[test]
    fn always_cleanup_superset_of_always_export_basics() {
        let c = always_cleanup();
        assert!(c.contains("PATH"));
        assert!(c.contains("XCURSOR_THEME"));
        assert!(c.contains("XDG_SESSION_ID")); // session_specific unioned
    }

    #[test]
    fn never_cleanup_protects_ssh() {
        let s = never_cleanup();
        assert!(s.contains("SSH_AUTH_SOCK"));
        assert!(!s.contains("PATH"));
    }

    #[test]
    fn var_policy_applies_add_and_remove_overrides() {
        let env = BTreeMap::from([
            ("UWSM_ALWAYS_EXPORT_VARNAMES".into(), "+FOO -PATH".into()),
            (
                "UWSM_NEVER_EXPORT_VARNAMES".into(),
                "BAR -XDG_SEAT 1BAD".into(),
            ),
            ("UWSM_ALWAYS_CLEANUP_VARNAMES".into(), "EXTRA".into()),
            ("UWSM_NEVER_CLEANUP_VARNAMES".into(), "-LANG +CUSTOM".into()),
        ]);
        let p = VarPolicy::from_env_map(&env);
        assert!(p.always_export.contains("FOO"));
        assert!(!p.always_export.contains("PATH"));
        assert!(p.never_export.contains("BAR"));
        // Session-specific vars stay excluded even if user writes -XDG_SEAT.
        assert!(p.never_export.contains("XDG_SEAT"));
        assert!(!p.never_export.contains("1BAD"));
        assert!(p.always_cleanup.contains("EXTRA"));
        assert!(!p.never_cleanup.contains("LANG"));
        assert!(p.never_cleanup.contains("CUSTOM"));
    }
}
