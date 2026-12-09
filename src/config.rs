//! Saved connections, stored in a human-editable TOML file.
//!
//! ```toml
//! [[connection]]
//! name = "local dev"
//! host = "localhost"
//! port = 5432
//! database = "app"
//! user = "postgres"
//! ssl_mode = "prefer"          # disable | prefer | require | verify-full
//! # password = "..."           # only written when "Save password" is ticked
//! ```
//!
//! Rules:
//! - names are unique (case-insensitive);
//! - the same server/database/user combination is saved only once;
//! - passwords are optional and stored in plain text, so the file is created
//!   with owner-only permissions (0600) on Unix;
//! - writes are atomic (temp file + rename);
//! - a file that fails to parse is never overwritten.

use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::db::{ConnectionParams, SslMode};

pub const FILE_NAME: &str = "connections.toml";
pub const APP_DIR: &str = "pg-column-reorder";
/// Environment variable overriding the connections file location.
pub const PATH_ENV: &str = "PG_REORDER_CONNECTIONS";

const HEADER: &str = "\
# pg-column-reorder saved connections.
# Edit freely; the app rewrites this file when connections are saved or deleted.
# ssl_mode: disable | prefer | require | verify-full
# Passwords are only stored when \"Save password\" is ticked, in plain text.

";

fn default_port() -> u16 {
    5432
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedConnection {
    pub name: String,
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    pub database: String,
    pub user: String,
    #[serde(default)]
    pub ssl_mode: SslMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

impl SavedConnection {
    pub fn from_params(name: &str, p: &ConnectionParams, save_password: bool) -> Self {
        Self {
            name: name.trim().to_owned(),
            host: p.host.trim().to_owned(),
            port: p.port,
            database: p.database.trim().to_owned(),
            user: p.user.trim().to_owned(),
            ssl_mode: p.ssl_mode,
            password: (save_password && !p.password.is_empty()).then(|| p.password.clone()),
        }
    }

    /// Connection parameters; the password is empty unless one was saved.
    pub fn to_params(&self) -> ConnectionParams {
        ConnectionParams {
            host: self.host.clone(),
            port: self.port,
            database: self.database.clone(),
            user: self.user.clone(),
            password: self.password.clone().unwrap_or_default(),
            ssl_mode: self.ssl_mode,
        }
    }

    /// Suggested name for unsaved parameters: `user@host:port/database`.
    pub fn default_name(p: &ConnectionParams) -> String {
        format!(
            "{}@{}:{}/{}",
            p.user.trim(),
            p.host.trim(),
            p.port,
            p.database.trim()
        )
    }

    /// Same server, database and user (what makes a connection unique).
    pub fn same_target(&self, other: &SavedConnection) -> bool {
        self.host.eq_ignore_ascii_case(&other.host)
            && self.port == other.port
            && self.database == other.database
            && self.user == other.user
    }

    /// `user@host:port/database`, for display.
    pub fn summary(&self) -> String {
        format!(
            "{}@{}:{}/{}",
            self.user, self.host, self.port, self.database
        )
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ConnectionsFile {
    #[serde(default, rename = "connection")]
    connections: Vec<SavedConnection>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveOutcome {
    Added,
    Updated,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    InvalidName,
    DuplicateName(String),
    DuplicateTarget {
        existing: String,
    },
    /// The file on disk could not be parsed; it is left untouched.
    FileHasErrors(String),
    Io(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName => write!(f, "the connection needs a name"),
            Self::DuplicateName(n) => write!(f, "a connection named \"{n}\" already exists"),
            Self::DuplicateTarget { existing } => write!(
                f,
                "this server, database and user are already saved as \"{existing}\"; select that entry to update it"
            ),
            Self::FileHasErrors(e) => write!(
                f,
                "the connections file has errors and was not modified; fix or move it first ({e})"
            ),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for StoreError {}

#[derive(Debug)]
pub struct ConnectionStore {
    path: PathBuf,
    connections: Vec<SavedConnection>,
    /// Set when the file exists but couldn't be read/parsed: saving is refused
    /// so a hand-edited file with a typo is never replaced.
    load_error: Option<String>,
}

impl ConnectionStore {
    /// `$PG_REORDER_CONNECTIONS`, else the platform config directory:
    /// Linux `$XDG_CONFIG_HOME` or `~/.config`, macOS
    /// `~/Library/Application Support`, Windows `%APPDATA%`.
    pub fn default_path() -> Option<PathBuf> {
        Self::default_path_from(|k| std::env::var_os(k))
    }

    fn default_path_from(env: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
        if let Some(p) = env(PATH_ENV).filter(|p| !p.is_empty()) {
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
        Some(base.join(APP_DIR).join(FILE_NAME))
    }

    /// Load the store. A missing file is an empty store; an unreadable or
    /// invalid file yields an empty, read-only store with `load_error` set.
    /// Returns warnings about entries that were skipped.
    pub fn load(path: PathBuf) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return (
                    Self {
                        path,
                        connections: Vec::new(),
                        load_error: None,
                    },
                    warnings,
                );
            }
            Err(e) => {
                let msg = format!("{}: {e}", path.display());
                return (
                    Self {
                        path,
                        connections: Vec::new(),
                        load_error: Some(msg),
                    },
                    warnings,
                );
            }
        };
        let parsed: ConnectionsFile = match toml::from_str(&text) {
            Ok(f) => f,
            Err(e) => {
                let msg = format!("{}: {}", path.display(), e.message());
                return (
                    Self {
                        path,
                        connections: Vec::new(),
                        load_error: Some(msg),
                    },
                    warnings,
                );
            }
        };

        let mut connections: Vec<SavedConnection> = Vec::new();
        for c in parsed.connections {
            if c.name.trim().is_empty() {
                warnings.push("skipped a saved connection without a name".into());
            } else if let Some(dup) = connections
                .iter()
                .find(|x| x.name.eq_ignore_ascii_case(&c.name))
            {
                warnings.push(format!(
                    "skipped duplicate connection name \"{}\"",
                    dup.name
                ));
            } else {
                connections.push(c);
            }
        }
        sort(&mut connections);
        (
            Self {
                path,
                connections,
                load_error: None,
            },
            warnings,
        )
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    pub fn connections(&self) -> &[SavedConnection] {
        &self.connections
    }

    pub fn find(&self, name: &str) -> Option<&SavedConnection> {
        self.connections
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(name.trim()))
    }

    /// Add or update a connection and write the file.
    ///
    /// `original` is the name the entry had when it was loaded into the form
    /// (`None` for a new connection), so editing an entry can also rename it.
    pub fn upsert(
        &mut self,
        original: Option<&str>,
        connection: SavedConnection,
    ) -> Result<SaveOutcome, StoreError> {
        if let Some(e) = &self.load_error {
            return Err(StoreError::FileHasErrors(e.clone()));
        }
        if connection.name.trim().is_empty() {
            return Err(StoreError::InvalidName);
        }
        let original_idx = original.and_then(|o| {
            self.connections
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(o))
        });
        let same_name_idx = self
            .connections
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(&connection.name));

        // Saving under a name that belongs to a different entry.
        if let (Some(i), Some(o)) = (same_name_idx, original_idx)
            && i != o
        {
            return Err(StoreError::DuplicateName(self.connections[i].name.clone()));
        }
        let target_idx = original_idx.or(same_name_idx);
        if let Some(existing) = self
            .connections
            .iter()
            .enumerate()
            .find(|(i, c)| Some(*i) != target_idx && c.same_target(&connection))
        {
            return Err(StoreError::DuplicateTarget {
                existing: existing.1.name.clone(),
            });
        }

        let mut updated = self.connections.clone();
        let outcome = match target_idx {
            Some(i) => {
                updated[i] = connection;
                SaveOutcome::Updated
            }
            None => {
                updated.push(connection);
                SaveOutcome::Added
            }
        };
        sort(&mut updated);
        write_file(&self.path, &updated)?;
        self.connections = updated;
        Ok(outcome)
    }

    /// Delete by name and write the file. Returns whether it existed.
    pub fn remove(&mut self, name: &str) -> Result<bool, StoreError> {
        if let Some(e) = &self.load_error {
            return Err(StoreError::FileHasErrors(e.clone()));
        }
        let mut updated = self.connections.clone();
        let before = updated.len();
        updated.retain(|c| !c.name.eq_ignore_ascii_case(name));
        if updated.len() == before {
            return Ok(false);
        }
        write_file(&self.path, &updated)?;
        self.connections = updated;
        Ok(true)
    }
}

fn sort(connections: &mut [SavedConnection]) {
    connections.sort_by_key(|c| c.name.to_lowercase());
}

fn write_file(path: &Path, connections: &[SavedConnection]) -> Result<(), StoreError> {
    let io =
        |what: &str, e: std::io::Error| StoreError::Io(format!("{what} {}: {e}", path.display()));
    let body = toml::to_string(&ConnectionsFile {
        connections: connections.to_vec(),
    })
    .map_err(|e| StoreError::Io(format!("serializing connections: {e}")))?;

    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        create_private_dir(dir).map_err(|e| io("creating directory for", e))?;
    }
    let tmp = path.with_extension("toml.tmp");
    {
        use std::io::Write as _;
        let mut file = open_private(&tmp).map_err(|e| io("writing", e))?;
        file.write_all(HEADER.as_bytes())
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

/// Create/truncate a file readable only by the owner (it may hold passwords).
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

    fn conn(name: &str, host: &str, db: &str) -> SavedConnection {
        SavedConnection {
            name: name.into(),
            host: host.into(),
            port: 5432,
            database: db.into(),
            user: "postgres".into(),
            ssl_mode: SslMode::Prefer,
            password: None,
        }
    }

    fn store() -> (tempfile::TempDir, ConnectionStore) {
        let dir = tempfile::tempdir().unwrap();
        let (s, w) = ConnectionStore::load(dir.path().join("nested/connections.toml"));
        assert!(w.is_empty());
        (dir, s)
    }

    #[test]
    fn missing_file_is_an_empty_store() {
        let (_d, s) = store();
        assert!(s.connections().is_empty());
        assert!(s.load_error().is_none());
    }

    #[test]
    fn round_trip_through_toml() {
        let (_d, mut s) = store();
        let mut prod = conn("Prod", "db.example.com", "app");
        prod.ssl_mode = SslMode::VerifyFull;
        prod.password = Some("s3cr3t \"quoted\"".into());
        assert_eq!(s.upsert(None, prod.clone()), Ok(SaveOutcome::Added));
        assert_eq!(
            s.upsert(None, conn("local", "localhost", "dev")),
            Ok(SaveOutcome::Added)
        );

        let text = std::fs::read_to_string(s.path()).unwrap();
        assert!(text.starts_with("# pg-column-reorder saved connections."));
        assert!(text.contains("[[connection]]"));
        assert!(text.contains("ssl_mode = \"verify-full\""));
        assert_eq!(
            text.matches("password").count() - HEADER.matches("password").count(),
            1
        );

        let (reloaded, warnings) = ConnectionStore::load(s.path().to_path_buf());
        assert!(warnings.is_empty());
        // sorted case-insensitively by name
        let names: Vec<_> = reloaded
            .connections()
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, ["local", "Prod"]);
        assert_eq!(reloaded.find("prod"), Some(&prod));
    }

    #[test]
    fn passwords_are_only_saved_on_request() {
        let p = ConnectionParams {
            password: "pw".into(),
            ..Default::default()
        };
        assert_eq!(SavedConnection::from_params("a", &p, false).password, None);
        assert_eq!(
            SavedConnection::from_params("a", &p, true)
                .password
                .as_deref(),
            Some("pw")
        );
        let empty = ConnectionParams::default();
        assert_eq!(
            SavedConnection::from_params("a", &empty, true).password,
            None
        );
    }

    #[test]
    fn names_are_unique_case_insensitively() {
        let (_d, mut s) = store();
        s.upsert(None, conn("Local", "localhost", "a")).unwrap();
        // Same name, new target: it's an update of that entry.
        assert_eq!(
            s.upsert(None, conn("local", "localhost", "b")),
            Ok(SaveOutcome::Updated)
        );
        assert_eq!(s.connections().len(), 1);
        assert_eq!(s.connections()[0].database, "b");

        // Renaming another entry onto an existing name is refused.
        s.upsert(None, conn("other", "otherhost", "c")).unwrap();
        assert_eq!(
            s.upsert(Some("other"), conn("LOCAL", "otherhost", "c")),
            Err(StoreError::DuplicateName("local".into()))
        );
    }

    #[test]
    fn same_server_database_user_is_saved_once() {
        let (_d, mut s) = store();
        s.upsert(None, conn("first", "localhost", "app")).unwrap();
        assert_eq!(
            s.upsert(None, conn("second", "LOCALHOST", "app")),
            Err(StoreError::DuplicateTarget {
                existing: "first".into()
            })
        );
        // Editing the entry itself (e.g. changing ssl_mode) is fine.
        let mut edited = conn("first", "localhost", "app");
        edited.ssl_mode = SslMode::Require;
        assert_eq!(s.upsert(Some("first"), edited), Ok(SaveOutcome::Updated));
    }

    #[test]
    fn rename_keeps_a_single_entry() {
        let (_d, mut s) = store();
        s.upsert(None, conn("old", "localhost", "app")).unwrap();
        assert_eq!(
            s.upsert(Some("old"), conn("new", "localhost", "app")),
            Ok(SaveOutcome::Updated)
        );
        let names: Vec<_> = s.connections().iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["new"]);
    }

    #[test]
    fn remove_and_empty_name() {
        let (_d, mut s) = store();
        s.upsert(None, conn("a", "h", "d")).unwrap();
        assert_eq!(
            s.upsert(None, conn("  ", "h2", "d")),
            Err(StoreError::InvalidName)
        );
        assert_eq!(s.remove("A"), Ok(true));
        assert_eq!(s.remove("A"), Ok(false));
        let (reloaded, _) = ConnectionStore::load(s.path().to_path_buf());
        assert!(reloaded.connections().is_empty());
    }

    #[test]
    fn broken_file_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connections.toml");
        std::fs::write(
            &path,
            "[[connection]]\nname = \"x\"\nport = \"not a number\"\n",
        )
        .unwrap();
        let (mut s, _) = ConnectionStore::load(path.clone());
        assert!(s.load_error().is_some());
        assert!(matches!(
            s.upsert(None, conn("y", "h", "d")),
            Err(StoreError::FileHasErrors(_))
        ));
        assert!(matches!(s.remove("x"), Err(StoreError::FileHasErrors(_))));
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("not a number")
        );
    }

    #[test]
    fn hand_edited_duplicates_are_skipped_with_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connections.toml");
        std::fs::write(
            &path,
            r#"
            [[connection]]
            name = "dev"
            host = "a"
            database = "d"
            user = "u"

            [[connection]]
            name = "DEV"
            host = "b"
            database = "d"
            user = "u"
            ssl_mode = "Require"   # old spelling still accepted
            "#,
        )
        .unwrap();
        let (s, warnings) = ConnectionStore::load(path);
        assert_eq!(s.connections().len(), 1);
        assert_eq!(s.connections()[0].host, "a");
        assert_eq!(s.connections()[0].port, 5432, "port defaults to 5432");
        assert_eq!(warnings.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn file_is_private_to_the_owner() {
        use std::os::unix::fs::PermissionsExt;
        let (_d, mut s) = store();
        s.upsert(None, conn("a", "h", "d")).unwrap();
        let mode = std::fs::metadata(s.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = std::fs::metadata(s.path().parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
    }

    #[test]
    fn default_path_honours_overrides() {
        let env = |vars: &'static [(&'static str, &'static str)]| {
            move |k: &str| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.into())
        };
        assert_eq!(
            ConnectionStore::default_path_from(env(&[
                (PATH_ENV, "/tmp/c.toml"),
                ("HOME", "/home/u")
            ])),
            Some(PathBuf::from("/tmp/c.toml"))
        );
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            assert_eq!(
                ConnectionStore::default_path_from(env(&[("HOME", "/home/u")])),
                Some(PathBuf::from(
                    "/home/u/.config/pg-column-reorder/connections.toml"
                ))
            );
            assert_eq!(
                ConnectionStore::default_path_from(env(&[
                    ("XDG_CONFIG_HOME", "/cfg"),
                    ("HOME", "/home/u")
                ])),
                Some(PathBuf::from("/cfg/pg-column-reorder/connections.toml"))
            );
        }
    }
}
