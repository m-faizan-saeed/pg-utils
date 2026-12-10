//! Saved queries, stored in a human-editable TOML file next to the saved
//! connections.
//!
//! ```toml
//! [[query]]
//! name = "Big orders"
//! folder = "Sales"
//! description = "Orders above a threshold"
//! read_only = true
//! sql = """
//! SELECT * FROM shop.orders
//! WHERE total >= {{min_total:numeric=100}}
//! LIMIT {{limit_rows:int=50}}"""
//! ```
//!
//! Rules (same as the connections file): names are unique ignoring case,
//! writes are atomic and owner-only, and a file that fails to parse is never
//! overwritten.

use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const FILE_NAME: &str = "queries.toml";
/// Environment variable overriding the queries file location.
pub const PATH_ENV: &str = "PG_REORDER_QUERIES";

const HEADER: &str = "\
# pg-column-reorder saved queries.
# Edit freely; the app rewrites this file when queries are saved or deleted.
# Placeholders: {{name}}, {{name:type}}, {{name:type=default}}, {{name:type=default|Label}}
# Types: text, int, numeric, float, bool, date, uuid.
# read_only = true runs the query inside BEGIN TRANSACTION READ ONLY.

";

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedQuery {
    pub name: String,
    /// Folder / category shown in the sidebar; empty = no folder.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub folder: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Run inside a read-only transaction (the default).
    #[serde(default = "yes")]
    pub read_only: bool,
    pub sql: String,
}

impl SavedQuery {
    pub fn new(name: impl Into<String>, sql: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            folder: String::new(),
            description: String::new(),
            read_only: true,
            sql: sql.into(),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct QueriesFile {
    #[serde(default, rename = "query")]
    queries: Vec<SavedQuery>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryStoreError {
    InvalidName,
    DuplicateName(String),
    NotFound(String),
    /// The file on disk could not be parsed; it is left untouched.
    FileHasErrors(String),
    Io(String),
}

impl fmt::Display for QueryStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName => write!(f, "the query needs a name"),
            Self::DuplicateName(n) => write!(f, "a query named \"{n}\" already exists"),
            Self::NotFound(n) => write!(f, "no saved query named \"{n}\""),
            Self::FileHasErrors(e) => write!(
                f,
                "the queries file has errors and was not modified; fix or move it first ({e})"
            ),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for QueryStoreError {}

/// What changed in the store, so open tabs can follow along.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryStoreChange {
    Saved {
        old_name: Option<String>,
        name: String,
    },
    Renamed {
        old_name: String,
        name: String,
    },
    Deleted(String),
}

#[derive(Debug)]
pub struct QueryStore {
    path: PathBuf,
    queries: Vec<SavedQuery>,
    load_error: Option<String>,
}

impl QueryStore {
    /// `$PG_REORDER_QUERIES`, else `<config dir>/pg-column-reorder/queries.toml`.
    pub fn default_path() -> Option<PathBuf> {
        super::config_file_path(PATH_ENV, FILE_NAME, |k| std::env::var_os(k))
    }

    /// Load the store. A missing file is an empty store; an unreadable or
    /// invalid file yields an empty, read-only store with `load_error` set.
    /// Returns warnings about entries that were skipped.
    pub fn load(path: PathBuf) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let empty = |path, load_error| Self {
            path,
            queries: Vec::new(),
            load_error,
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return (empty(path, None), warnings);
            }
            Err(e) => {
                let msg = format!("{}: {e}", path.display());
                return (empty(path, Some(msg)), warnings);
            }
        };
        let parsed: QueriesFile = match toml::from_str(&text) {
            Ok(p) => p,
            Err(e) => {
                let msg = format!("{}: {}", path.display(), e.to_string().trim());
                return (empty(path, Some(msg)), warnings);
            }
        };
        let mut queries: Vec<SavedQuery> = Vec::new();
        for mut q in parsed.queries {
            q.name = q.name.trim().to_owned();
            if q.name.is_empty() {
                warnings.push("skipped a saved query without a name".into());
            } else if let Some(dup) = queries
                .iter()
                .find(|x| x.name.eq_ignore_ascii_case(&q.name))
            {
                warnings.push(format!("skipped duplicate query name \"{}\"", dup.name));
            } else {
                queries.push(q);
            }
        }
        sort(&mut queries);
        (
            Self {
                path,
                queries,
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

    /// Sorted by folder, then name (case-insensitive).
    pub fn queries(&self) -> &[SavedQuery] {
        &self.queries
    }

    pub fn find(&self, name: &str) -> Option<&SavedQuery> {
        let name = name.trim();
        self.queries
            .iter()
            .find(|q| q.name.eq_ignore_ascii_case(name))
    }

    /// Distinct non-empty folder names, sorted.
    pub fn folders(&self) -> Vec<String> {
        let mut f: Vec<String> = self
            .queries
            .iter()
            .filter(|q| !q.folder.is_empty())
            .map(|q| q.folder.clone())
            .collect();
        f.sort_by_key(|s| s.to_lowercase());
        f.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        f
    }

    /// Add or update a query and write the file.
    ///
    /// `original` is the name the query was loaded under (`None` for a new
    /// query), so saving can also rename it.
    pub fn upsert(
        &mut self,
        original: Option<&str>,
        mut query: SavedQuery,
    ) -> Result<QueryStoreChange, QueryStoreError> {
        self.writable()?;
        query.name = query.name.trim().to_owned();
        query.folder = query.folder.trim().to_owned();
        if query.name.is_empty() {
            return Err(QueryStoreError::InvalidName);
        }
        let original_idx = original.and_then(|o| self.position(o));
        if let Some(i) = self.position(&query.name)
            && Some(i) != original_idx
        {
            return Err(QueryStoreError::DuplicateName(self.queries[i].name.clone()));
        }
        let mut updated = self.queries.clone();
        let old_name = match original_idx {
            Some(i) => Some(std::mem::replace(&mut updated[i], query.clone()).name),
            None => {
                updated.push(query.clone());
                None
            }
        };
        self.commit(updated)?;
        Ok(QueryStoreChange::Saved {
            old_name,
            name: query.name,
        })
    }

    pub fn rename(&mut self, old: &str, new: &str) -> Result<QueryStoreChange, QueryStoreError> {
        self.writable()?;
        let new = new.trim();
        if new.is_empty() {
            return Err(QueryStoreError::InvalidName);
        }
        let i = self
            .position(old)
            .ok_or_else(|| QueryStoreError::NotFound(old.to_owned()))?;
        if let Some(j) = self.position(new)
            && j != i
        {
            return Err(QueryStoreError::DuplicateName(self.queries[j].name.clone()));
        }
        let mut updated = self.queries.clone();
        let old_name = std::mem::replace(&mut updated[i].name, new.to_owned());
        self.commit(updated)?;
        Ok(QueryStoreChange::Renamed {
            old_name,
            name: new.to_owned(),
        })
    }

    /// Copy a query under a free name ("X (copy)", "X (copy 2)", ...).
    pub fn duplicate(&mut self, name: &str) -> Result<QueryStoreChange, QueryStoreError> {
        let mut copy = self
            .find(name)
            .cloned()
            .ok_or_else(|| QueryStoreError::NotFound(name.to_owned()))?;
        copy.name = self.free_name(&format!("{} (copy)", copy.name));
        self.upsert(None, copy)
    }

    /// `base`, or `base 2`, `base 3`, ... whichever is not taken yet.
    pub fn free_name(&self, base: &str) -> String {
        let base = base.trim();
        if self.position(base).is_none() {
            return base.to_owned();
        }
        (2..)
            .map(|n| format!("{base} {n}"))
            .find(|n| self.position(n).is_none())
            .expect("unbounded")
    }

    pub fn remove(&mut self, name: &str) -> Result<QueryStoreChange, QueryStoreError> {
        self.writable()?;
        let i = self
            .position(name)
            .ok_or_else(|| QueryStoreError::NotFound(name.to_owned()))?;
        let mut updated = self.queries.clone();
        let removed = updated.remove(i);
        self.commit(updated)?;
        Ok(QueryStoreChange::Deleted(removed.name))
    }

    fn position(&self, name: &str) -> Option<usize> {
        let name = name.trim();
        self.queries
            .iter()
            .position(|q| q.name.eq_ignore_ascii_case(name))
    }

    fn writable(&self) -> Result<(), QueryStoreError> {
        match &self.load_error {
            Some(e) => Err(QueryStoreError::FileHasErrors(e.clone())),
            None => Ok(()),
        }
    }

    fn commit(&mut self, mut updated: Vec<SavedQuery>) -> Result<(), QueryStoreError> {
        sort(&mut updated);
        let body = toml::to_string(&QueriesFile {
            queries: updated.clone(),
        })
        .map_err(|e| QueryStoreError::Io(format!("serializing queries: {e}")))?;
        super::write_private_atomic(&self.path, HEADER, &body).map_err(QueryStoreError::Io)?;
        self.queries = updated;
        Ok(())
    }
}

fn sort(queries: &mut [SavedQuery]) {
    queries.sort_by_key(|q| (q.folder.to_lowercase(), q.name.to_lowercase()));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, QueryStore) {
        let dir = tempfile::tempdir().unwrap();
        let (s, w) = QueryStore::load(dir.path().join("nested/queries.toml"));
        assert!(w.is_empty());
        (dir, s)
    }

    #[test]
    fn round_trip_keeps_multiline_sql() {
        let (_d, mut s) = store();
        let mut q = SavedQuery::new(
            "Big orders",
            "SELECT *\nFROM shop.orders\nWHERE note = 'it''s \"x\" \\ y'\n  AND total >= {{min:numeric=100}}",
        );
        q.folder = "Sales".into();
        q.description = "Orders above a threshold".into();
        q.read_only = false;
        assert_eq!(
            s.upsert(None, q.clone()),
            Ok(QueryStoreChange::Saved {
                old_name: None,
                name: "Big orders".into()
            })
        );
        let text = std::fs::read_to_string(s.path()).unwrap();
        assert!(text.starts_with("# pg-column-reorder saved queries."));
        assert!(text.contains("[[query]]"));
        let (reloaded, w) = QueryStore::load(s.path().to_path_buf());
        assert!(w.is_empty());
        assert_eq!(reloaded.queries(), &[q]);
    }

    #[test]
    fn read_only_defaults_to_true_and_names_are_unique() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queries.toml");
        std::fs::write(
            &path,
            "[[query]]\nname = \"a\"\nsql = \"select 1\"\n\n[[query]]\nname = \"A\"\nsql = \"select 2\"\n\n[[query]]\nname = \" \"\nsql = \"x\"\n",
        )
        .unwrap();
        let (s, w) = QueryStore::load(path);
        assert_eq!(s.queries().len(), 1);
        assert!(s.queries()[0].read_only);
        assert_eq!(w.len(), 2);
    }

    #[test]
    fn rename_duplicate_delete() {
        let (_d, mut s) = store();
        s.upsert(None, SavedQuery::new("one", "select 1")).unwrap();
        s.upsert(None, SavedQuery::new("two", "select 2")).unwrap();
        assert_eq!(
            s.upsert(None, SavedQuery::new("ONE", "x")),
            Err(QueryStoreError::DuplicateName("one".into()))
        );
        assert_eq!(
            s.rename("one", "Two"),
            Err(QueryStoreError::DuplicateName("two".into()))
        );
        assert!(s.rename("one", "first").is_ok());
        assert!(s.find("one").is_none());
        assert_eq!(s.find("FIRST").unwrap().sql, "select 1");

        s.duplicate("first").unwrap();
        s.duplicate("first").unwrap();
        assert!(s.find("first (copy)").is_some());
        assert!(s.find("first (copy) 2").is_some());

        assert_eq!(
            s.remove("first"),
            Ok(QueryStoreChange::Deleted("first".into()))
        );
        assert_eq!(
            s.remove("first"),
            Err(QueryStoreError::NotFound("first".into()))
        );
        // Saving under its own name (an update) is fine; renaming on save too.
        assert!(
            s.upsert(Some("two"), SavedQuery::new("2nd", "select 2"))
                .is_ok()
        );
        assert_eq!(s.queries().len(), 3);
    }

    #[test]
    fn broken_file_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queries.toml");
        std::fs::write(&path, "[[query]\nname = ").unwrap();
        let (mut s, _) = QueryStore::load(path.clone());
        assert!(s.load_error().is_some());
        assert!(matches!(
            s.upsert(None, SavedQuery::new("x", "select 1")),
            Err(QueryStoreError::FileHasErrors(_))
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[[query]\nname = ");
    }

    #[test]
    fn folders_are_distinct_and_sorted() {
        let (_d, mut s) = store();
        for (n, f) in [("a", "Sales"), ("b", "ops"), ("c", "sales"), ("d", "")] {
            let mut q = SavedQuery::new(n, "select 1");
            q.folder = f.into();
            s.upsert(None, q).unwrap();
        }
        assert_eq!(s.folders(), ["ops", "Sales"]);
    }
}
