//! Safety analysis shown above the SQL preview.

use std::collections::BTreeSet;

use super::generator::unsupported_reason;
use crate::model::{ConstraintKind, IdentityKind, TableMetadata, ViewKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// The script will fail or must not be run.
    Danger,
    /// Operational impact the user should plan for.
    Warning,
    /// Good to know; handled automatically.
    Info,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafetyWarning {
    pub severity: Severity,
    pub message: String,
}

impl SafetyWarning {
    fn new(severity: Severity, message: impl Into<String>) -> Self {
        Self {
            severity,
            message: message.into(),
        }
    }
}

/// `1234567.0` -> `1.2M`
pub fn human_count(n: f64) -> String {
    let n = n.max(0.0);
    if n >= 1e9 {
        format!("{:.1}B", n / 1e9)
    } else if n >= 1e6 {
        format!("{:.1}M", n / 1e6)
    } else if n >= 1e3 {
        format!("{:.1}K", n / 1e3)
    } else {
        format!("{n:.0}")
    }
}

/// `1536` -> `1.5 KiB`
pub fn human_bytes(bytes: i64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes.max(0) as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[unit])
    }
}

/// Row count above which the lock duration deserves a warning.
const LARGE_TABLE_ROWS: f64 = 100_000.0;
const LARGE_TABLE_BYTES: i64 = 1 << 30;

/// Analyze `meta` for hazards. `current_user` is the connected role, if known.
pub fn analyze(
    meta: &TableMetadata,
    order: &[usize],
    current_user: Option<&str>,
) -> Vec<SafetyWarning> {
    use Severity::*;
    let mut w = Vec::new();

    if let Some(reason) = unsupported_reason(meta) {
        w.push(SafetyWarning::new(
            Danger,
            format!("Cannot generate a migration: {reason}."),
        ));
        return w;
    }

    if !meta.unhandled_dependencies.is_empty() {
        w.push(SafetyWarning::new(
            Danger,
            format!(
                "{} object(s) depend on this table and can't be recreated automatically, so DROP TABLE will fail: {}. Drop and recreate them manually around the migration.",
                meta.unhandled_dependencies.len(),
                meta.unhandled_dependencies.join("; ")
            ),
        ));
    }

    if let Some(user) = current_user
        && user != meta.owner
    {
        w.push(SafetyWarning::new(
                Warning,
                format!(
                    "You are connected as \"{user}\" but the table is owned by \"{}\". Only the owner (or a member of that role, or a superuser) can drop and recreate it.",
                    meta.owner
                ),
            ));
    }

    let unchanged = order.iter().enumerate().all(|(pos, &i)| pos == i);
    if unchanged {
        w.push(SafetyWarning::new(
            Info,
            "Column order is unchanged. Running the script would still rewrite the table (reclaiming dropped columns and bloat) but is otherwise a no-op.",
        ));
    }

    // Lock duration / size.
    if meta.estimated_rows < 0.0 {
        w.push(SafetyWarning::new(
            Warning,
            format!(
                "Row count unknown (table never analyzed; size {}). The ACCESS EXCLUSIVE lock blocks all reads and writes while the data is copied.",
                human_bytes(meta.total_bytes)
            ),
        ));
    } else if meta.estimated_rows >= LARGE_TABLE_ROWS || meta.total_bytes >= LARGE_TABLE_BYTES {
        w.push(SafetyWarning::new(
            Warning,
            format!(
                "Table has {} estimated rows (reltuples) and is {} on disk. The ACCESS EXCLUSIVE lock will block reads and writes for the whole data copy and index rebuild; schedule a maintenance window.",
                human_count(meta.estimated_rows),
                human_bytes(meta.total_bytes)
            ),
        ));
    } else {
        w.push(SafetyWarning::new(
            Info,
            format!(
                "Table has {} estimated rows ({}). The ACCESS EXCLUSIVE lock is held until COMMIT.",
                human_count(meta.estimated_rows),
                human_bytes(meta.total_bytes)
            ),
        ));
    }
    if meta.total_bytes >= LARGE_TABLE_BYTES {
        w.push(SafetyWarning::new(
            Warning,
            format!(
                "The copy needs roughly {} of free disk space (plus WAL) until the old table is dropped at COMMIT.",
                human_bytes(meta.total_bytes)
            ),
        ));
    }

    // Dependent views.
    if !meta.dependent_views.is_empty() {
        let mats = meta
            .dependent_views
            .iter()
            .filter(|v| v.kind == ViewKind::Materialized)
            .count();
        let mut msg = format!(
            "{} dependent view(s) detected and included in the script (dropped and recreated): {}.",
            meta.dependent_views.len(),
            meta.dependent_views
                .iter()
                .map(|v| v.name.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
        if mats > 0 {
            msg.push_str(&format!(
                " {mats} of them are materialized and will be re-populated, re-running their queries inside the lock."
            ));
        }
        w.push(SafetyWarning::new(Warning, msg));

        let foreign_owners: BTreeSet<_> = meta
            .dependent_views
            .iter()
            .filter(|v| Some(v.owner.as_str()) != current_user)
            .map(|v| v.owner.as_str())
            .collect();
        if current_user.is_some() && !foreign_owners.is_empty() {
            w.push(SafetyWarning::new(
                Warning,
                format!(
                    "Some dependent views are owned by other roles ({}); dropping and re-owning them requires membership in those roles.",
                    foreign_owners.into_iter().collect::<Vec<_>>().join(", ")
                ),
            ));
        }
    }

    // Incoming foreign keys.
    if !meta.incoming_foreign_keys.is_empty() {
        let tables: BTreeSet<_> = meta
            .incoming_foreign_keys
            .iter()
            .map(|f| f.table.to_string())
            .collect();
        w.push(SafetyWarning::new(
            Warning,
            format!(
                "{} foreign key(s) on {} other table(s) reference this table ({}). They are dropped and re-added, which locks and re-validates (scans) those tables.",
                meta.incoming_foreign_keys.len(),
                tables.len(),
                tables.into_iter().collect::<Vec<_>>().join(", ")
            ),
        ));
    }

    if !meta.publications.is_empty() {
        w.push(SafetyWarning::new(
            Warning,
            format!(
                "The table is in publication(s) {}. It is removed and re-added; subscribers must run ALTER SUBSCRIPTION ... REFRESH PUBLICATION and may resync the table.",
                meta.publications
                    .iter()
                    .map(|p| p.publication.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    }

    let invalid: Vec<_> = meta
        .indexes
        .iter()
        .filter(|i| !i.is_valid)
        .map(|i| i.name.as_str())
        .collect();
    if !invalid.is_empty() {
        w.push(SafetyWarning::new(
            Warning,
            format!(
                "Invalid index(es) {} will NOT be recreated (left over from a failed CREATE INDEX CONCURRENTLY).",
                invalid.join(", ")
            ),
        ));
    }

    // Informational: what the script takes care of.
    if !meta.triggers.is_empty() {
        w.push(SafetyWarning::new(
            Info,
            format!(
                "{} trigger(s) are recreated after the copy, so they do not fire for the copied rows.",
                meta.triggers.len()
            ),
        ));
    }
    if !meta.sequences.is_empty() {
        w.push(SafetyWarning::new(
            Info,
            format!(
                "{} owned sequence(s) keep their current position and are synced with setval().",
                meta.sequences.len()
            ),
        ));
    }
    if meta
        .columns
        .iter()
        .any(|c| c.identity == Some(IdentityKind::Always))
    {
        w.push(SafetyWarning::new(
            Info,
            "GENERATED ALWAYS identity values are preserved with OVERRIDING SYSTEM VALUE.",
        ));
    }
    let not_valid = meta
        .constraints
        .iter()
        .filter(|c| {
            !c.validated && matches!(c.kind, ConstraintKind::Check | ConstraintKind::ForeignKey)
        })
        .count();
    if not_valid > 0 {
        w.push(SafetyWarning::new(
            Info,
            format!("{not_valid} NOT VALID constraint(s) are re-added after the copy and stay NOT VALID."),
        ));
    }
    if meta.force_row_security {
        w.push(SafetyWarning::new(
            Info,
            "FORCE ROW LEVEL SECURITY is lifted on the old table during the copy so no rows are filtered out, then restored.",
        ));
    }
    if meta.dropped_column_count > 0 {
        w.push(SafetyWarning::new(
            Info,
            format!(
                "{} previously dropped column(s) will be physically removed.",
                meta.dropped_column_count
            ),
        ));
    }
    if meta.persistence == 'u' {
        w.push(SafetyWarning::new(
            Info,
            "The table is UNLOGGED and stays UNLOGGED.",
        ));
    }

    w.sort_by_key(|x| x.severity);
    w
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;

    fn table() -> TableMetadata {
        let mut t = TableMetadata::empty("public", "t");
        t.columns = vec![
            ColumnInfo::simple(1, "a", "integer"),
            ColumnInfo::simple(2, "b", "text"),
        ];
        t
    }

    #[test]
    fn large_tables_warn_about_lock() {
        let mut t = table();
        t.estimated_rows = 1_234_567.0;
        let w = analyze(&t, &[1, 0], Some("postgres"));
        assert!(w.iter().any(|w| w.severity == Severity::Warning
            && w.message.contains("1.2M estimated rows")
            && w.message.contains("ACCESS EXCLUSIVE")));
    }

    #[test]
    fn dependent_views_are_reported() {
        let mut t = table();
        for n in ["v1", "v2"] {
            t.dependent_views.push(ViewDependency {
                name: QualifiedName::new("public", n),
                kind: ViewKind::View,
                level: 1,
                definition: "SELECT 1".into(),
                owner: "postgres".into(),
                options: vec![],
                tablespace: None,
                populated: true,
                comment: None,
                column_comments: vec![],
                grants: vec![],
                indexes: vec![],
                triggers: vec![],
            });
        }
        let w = analyze(&t, &[1, 0], Some("postgres"));
        assert!(
            w.iter()
                .any(|w| w.message.starts_with("2 dependent view(s) detected"))
        );
    }

    #[test]
    fn unhandled_dependencies_are_dangerous_and_sorted_first() {
        let mut t = table();
        t.unhandled_dependencies = vec!["function public.f()".into()];
        let w = analyze(&t, &[1, 0], Some("postgres"));
        assert_eq!(w[0].severity, Severity::Danger);
    }

    #[test]
    fn unchanged_order_is_noted() {
        let w = analyze(&table(), &[0, 1], None);
        assert!(
            w.iter()
                .any(|w| w.message.starts_with("Column order is unchanged"))
        );
    }

    #[test]
    fn humanize() {
        assert_eq!(human_count(950.0), "950");
        assert_eq!(human_count(1_234_567.0), "1.2M");
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.0 GiB");
    }
}
