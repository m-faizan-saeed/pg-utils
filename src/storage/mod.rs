//! Local files owned by the app: where they live and how they are written.
//!
//! Every file is human-editable TOML in the platform config directory,
//! written atomically (temp file + rename) with owner-only permissions on
//! Unix. Pure `std`: no C libraries, so static musl / static-CRT builds are
//! unaffected.

pub mod queries;

use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// Directory name under the platform config directory.
pub const APP_DIR: &str = "pg-column-reorder";

/// `$<env_var>` if set, else `<config dir>/pg-column-reorder/<file_name>`.
///
/// The config directory is `$XDG_CONFIG_HOME` or `~/.config` on Linux and
/// other Unixes, `~/Library/Application Support` on macOS and `%APPDATA%` on
/// Windows.
pub fn config_file_path(
    env_var: &str,
    file_name: &str,
    env: impl Fn(&str) -> Option<OsString>,
) -> Option<PathBuf> {
    if let Some(p) = env(env_var).filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    let base = if cfg!(windows) {
        env("APPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        env("HOME").map(|h| PathBuf::from(h).join("Library/Application Support"))
    } else {
        env("XDG_CONFIG_HOME")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .or_else(|| env("HOME").map(|h| PathBuf::from(h).join(".config")))
    }?;
    Some(base.join(APP_DIR).join(file_name))
}

/// Replace `path` with `header` + `body` atomically: write a private temp
/// file next to it, sync, then rename over the original. Parent directories
/// are created (0700 on Unix).
pub fn write_private_atomic(path: &Path, header: &str, body: &str) -> Result<(), String> {
    let io = |what: &str, e: std::io::Error| format!("{what} {}: {e}", path.display());
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        create_private_dir(dir).map_err(|e| io("creating directory for", e))?;
    }
    let mut tmp_name = path.file_name().map(OsString::from).unwrap_or_default();
    tmp_name.push(".tmp");
    let tmp = path.with_file_name(tmp_name);
    {
        let mut file = open_private(&tmp).map_err(|e| io("writing", e))?;
        file.write_all(header.as_bytes())
            .and_then(|()| file.write_all(body.as_bytes()))
            .and_then(|()| file.sync_all())
            .map_err(|e| io("writing", e))?;
    }
    std::fs::rename(&tmp, path).map_err(|e| io("replacing", e))
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// Create/truncate a file readable only by the owner (it may hold passwords
/// or sensitive SQL).
#[cfg(unix)]
fn open_private(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    // `mode` only applies on creation; fix up a pre-existing temp file too.
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

#[cfg(not(unix))]
fn open_private(path: &Path) -> std::io::Result<std::fs::File> {
    // On Windows, files under %APPDATA% are private to the user by default.
    std::fs::File::create(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_override_wins() {
        let env = |k: &str| match k {
            "MY_FILE" => Some(OsString::from("/tmp/x.toml")),
            "HOME" => Some(OsString::from("/home/u")),
            _ => None,
        };
        assert_eq!(
            config_file_path("MY_FILE", "q.toml", env),
            Some(PathBuf::from("/tmp/x.toml"))
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn xdg_then_home() {
        let xdg = |k: &str| match k {
            "XDG_CONFIG_HOME" => Some(OsString::from("/cfg")),
            "HOME" => Some(OsString::from("/home/u")),
            _ => None,
        };
        assert_eq!(
            config_file_path("UNSET", "q.toml", xdg),
            Some(PathBuf::from("/cfg/pg-column-reorder/q.toml"))
        );
        let home = |k: &str| (k == "HOME").then(|| OsString::from("/home/u"));
        assert_eq!(
            config_file_path("UNSET", "q.toml", home),
            Some(PathBuf::from("/home/u/.config/pg-column-reorder/q.toml"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b/file.toml");
        write_private_atomic(&path, "# h\n", "x = 1\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "# h\nx = 1\n");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!dir.path().join("a/b/file.toml.tmp").exists());
    }
}
