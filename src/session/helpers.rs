//! Embedded shell helpers (adapted from uwsm's `uwsm-libexec/`) and their
//! runtime extraction. Per the porting plan we reuse the POSIX scripts verbatim
//! rather than reimplementing the profile/env-file sourcing in Rust.
//!
//! License/attribution for the adapted scripts is to be reconciled (follow-up).

use crate::error::{Error, Result};
use crate::util::xdg;
use std::path::{Path, PathBuf};

const PREPARE_ENV_SH: &str = include_str!("../../libexec/prepare-env.sh");
const SIGNAL_HANDLER_SH: &str = include_str!("../../libexec/signal-handler.sh");

/// Extract a named helper into `$XDG_RUNTIME_DIR/wsmr/libexec/`, mark it
/// executable, and return its path.
pub fn extract(name: &str) -> Result<PathBuf> {
    let body = match name {
        "prepare-env.sh" => PREPARE_ENV_SH,
        "signal-handler.sh" => SIGNAL_HANDLER_SH,
        _ => return Err(Error::InvalidArg(format!("unknown helper script {name:?}"))),
    };
    let dir = xdg::runtime_dir()?.join("wsmr").join("libexec");
    std::fs::create_dir_all(&dir).map_err(|e| Error::io(&dir, e))?;
    let path = dir.join(name);
    if is_up_to_date(&path, body) {
        return Ok(path);
    }
    std::fs::write(&path, body).map_err(|e| Error::io(&path, e))?;
    set_executable(&path)?;
    Ok(path)
}

fn is_up_to_date(path: &Path, expected: &str) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o777 != 0o755 {
            return false;
        }
    }
    std::fs::read_to_string(path).ok().as_deref() == Some(expected)
}

#[cfg(unix)]
fn set_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| Error::io(path, e))
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_scripts_present() {
        assert!(PREPARE_ENV_SH.contains("__RANDOM_MARK__"));
        assert!(SIGNAL_HANDLER_SH.contains("systemctl --user"));
    }

    #[test]
    fn extract_is_idempotent_and_overwrites_drift() {
        let td = crate::testutil::TempDir::new("helpers");
        crate::testutil::with_env(
            &[("XDG_RUNTIME_DIR", Some(td.path().to_str().unwrap()))],
            || {
                let p = extract("signal-handler.sh").unwrap();
                assert!(is_up_to_date(&p, SIGNAL_HANDLER_SH));
                let p2 = extract("signal-handler.sh").unwrap();
                assert_eq!(p, p2);

                std::fs::write(&p, "drifted").unwrap();
                assert!(!is_up_to_date(&p, SIGNAL_HANDLER_SH));
                extract("signal-handler.sh").unwrap();
                assert!(is_up_to_date(&p, SIGNAL_HANDLER_SH));
            },
        );
    }
}
