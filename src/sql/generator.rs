//! Deterministic builder for the column-reorder migration script.
//!
//! PostgreSQL cannot reorder columns in place, so the script rebuilds the
//! table: create a copy with the new column order, move the rows, swap the
//! tables and put back everything that was attached to the old one. All of
//! it runs in a single transaction under an `ACCESS EXCLUSIVE` lock.
//!
//! The same input always produces byte-identical output (no timestamps, no
//! hash-map iteration), which keeps the preview stable and makes the script
//! diffable and testable.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};

use super::ident::{
    dollar_quote_tag, format_reloption, identifier_with_suffix, qualified, quote_ident,
    quote_literal, quote_role,
};
use crate::model::{
    ColumnGrant, ColumnInfo, ConstraintInfo, ConstraintKind, GeneratedKind, GrantInfo,
    IdentityKind, IndexInfo, SequenceInfo, SequenceKind, TableMetadata, TriggerInfo, ViewKind,
};

/// Suffix of the temporary table that receives the reordered columns.
pub const NEW_TABLE_SUFFIX: &str = "__reorder_new";
/// Suffix of temporary names for objects living in the schema-wide relation
/// namespace (constraint indexes, identity sequences) while the old table
/// still exists.
pub const TEMP_SUFFIX: &str = "__reorder_tmp";

/// Column options (`attoptions`) a user can set with `ALTER COLUMN ... SET`.
/// Anything else is server-managed (some distribution builds stamp columns
/// with internal options) and must not be replayed.
const USER_ATTRIBUTE_OPTIONS: &[&str] = &["n_distinct", "n_distinct_inherited"];

fn is_user_attribute_option(option: &str) -> bool {
    let key = option.split_once('=').map_or(option, |(k, _)| k);
    USER_ATTRIBUTE_OPTIONS.contains(&key)
}

/// How the transaction ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finish {
    /// The real migration.
    Commit,
    /// Dry run: execute everything, then throw it away.
    Rollback,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerateOptions {
    pub finish: Finish,
    /// Abort the transaction if the copy doesn't contain exactly as many rows
    /// as the source table.
    pub verify_row_count: bool,
}

impl Default for GenerateOptions {
    fn default() -> Self {
        Self {
            finish: Finish::Commit,
            verify_row_count: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GenerateError {
    /// `order` is not a permutation of the table's columns.
    InvalidOrder(String),
    /// The table uses a feature this tool refuses to rebuild.
    Unsupported(String),
}

impl fmt::Display for GenerateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidOrder(m) => write!(f, "invalid column order: {m}"),
            Self::Unsupported(m) => write!(f, "unsupported table: {m}"),
        }
    }
}

impl std::error::Error for GenerateError {}

/// Tables whose column order is dictated by something else, or whose rebuild
/// would need to touch other tables' structure, are refused.
pub fn unsupported_reason(meta: &TableMetadata) -> Option<String> {
    if meta.relkind == 'p' {
        return Some("partitioned tables can't be rebuilt by this tool (partitions share the parent's column layout)".into());
    }
    if meta.is_partition {
        return Some(
            "the table is a partition; its columns must match the partitioned parent".into(),
        );
    }
    if meta.has_inheritance_parent {
        return Some(
            "the table inherits from another table; inherited columns can't be reordered".into(),
        );
    }
    if meta.has_inheritance_children {
        return Some(
            "other tables inherit from this table; rebuilding it would detach them".into(),
        );
    }
    if meta.is_typed_table {
        return Some("the table is a typed table (CREATE TABLE ... OF type); its column order comes from the type".into());
    }
    None
}

/// Check that `order` is a permutation of `0..meta.columns.len()`.
pub fn validate_order(meta: &TableMetadata, order: &[usize]) -> Result<(), GenerateError> {
    let n = meta.columns.len();
    if n == 0 {
        return Err(GenerateError::InvalidOrder(
            "the table has no columns".into(),
        ));
    }
    if order.len() != n {
        return Err(GenerateError::InvalidOrder(format!(
            "expected {n} columns, got {}",
            order.len()
        )));
    }
    let mut seen = vec![false; n];
    for &i in order {
        if i >= n {
            return Err(GenerateError::InvalidOrder(format!(
                "column index {i} out of range"
            )));
        }
        if std::mem::replace(&mut seen[i], true) {
            return Err(GenerateError::InvalidOrder(format!(
                "column {} listed twice",
                meta.columns[i].name
            )));
        }
    }
    Ok(())
}

/// Accumulates the script with section headers.
struct Script {
    out: String,
}

impl Script {
    fn new() -> Self {
        Self {
            out: String::with_capacity(8 * 1024),
        }
    }

    fn step(&mut self, number: &str, title: &str) {
        let _ = write!(
            self.out,
            "\n-- -------------------------------------------------------------------------\n\
             -- {number}. {title}\n\
             -- -------------------------------------------------------------------------\n"
        );
    }

    fn comment(&mut self, text: &str) {
        for line in text.lines() {
            if line.is_empty() {
                self.out.push_str("--\n");
            } else {
                let _ = writeln!(self.out, "-- {line}");
            }
        }
    }

    fn nothing(&mut self) {
        self.out.push_str("-- (nothing to do)\n");
    }

    /// Append one statement, normalising the trailing semicolon.
    fn stmt(&mut self, sql: impl AsRef<str>) {
        let sql = sql.as_ref().trim();
        let sql = sql.strip_suffix(';').unwrap_or(sql).trim_end();
        self.out.push_str(sql);
        self.out.push_str(";\n");
    }

    fn blank(&mut self) {
        self.out.push('\n');
    }
}

/// Generate the full migration script.
///
/// `order[i]` is the index (into `meta.columns`) of the column that should
/// end up at position `i + 1`.
pub fn generate_migration(
    meta: &TableMetadata,
    order: &[usize],
    options: &GenerateOptions,
) -> Result<String, GenerateError> {
    if let Some(reason) = unsupported_reason(meta) {
        return Err(GenerateError::Unsupported(reason));
    }
    validate_order(meta, order)?;

    let g = Generator::new(meta, order);
    let mut s = Script::new();

    g.header(&mut s, options);

    s.step("1", "Start transaction");
    s.stmt("BEGIN");

    s.step(
        "2",
        "Lock the table (blocks all reads and writes until COMMIT)",
    );
    s.stmt(format!("LOCK TABLE {} IN ACCESS EXCLUSIVE MODE", g.table));

    g.drop_views(&mut s);
    g.create_new_table(&mut s);
    g.copy_data(&mut s, options);
    g.drop_incoming_fks(&mut s);

    s.step(
        "7",
        "Drop the old table (no CASCADE: anything unexpected aborts the script)",
    );
    s.stmt(format!("DROP TABLE {} RESTRICT", g.table));

    s.step("8", "Rename the new table into place");
    s.stmt(format!(
        "ALTER TABLE {} RENAME TO {}",
        g.new_table,
        quote_ident(&meta.name)
    ));

    g.rename_temporaries(&mut s);
    g.recreate_indexes(&mut s);
    g.recreate_foreign_keys(&mut s);
    g.recreate_triggers_rules_policies(&mut s);
    g.sync_sequences(&mut s);
    g.reapply_privileges_and_comments(&mut s);
    g.recreate_views(&mut s);

    match options.finish {
        Finish::Commit => {
            s.step("16", "Commit");
            s.stmt("COMMIT");
        }
        Finish::Rollback => {
            s.step("16", "Dry run: roll everything back");
            s.stmt("ROLLBACK");
        }
    }

    Ok(s.out)
}

struct Generator<'a> {
    meta: &'a TableMetadata,
    order: &'a [usize],
    /// Quoted, qualified original table name.
    table: String,
    /// Quoted, qualified temporary table name.
    new_table: String,
}

impl<'a> Generator<'a> {
    fn new(meta: &'a TableMetadata, order: &'a [usize]) -> Self {
        let new_table_raw = identifier_with_suffix(&meta.name, NEW_TABLE_SUFFIX);
        Self {
            table: qualified(&meta.schema, &meta.name),
            new_table: qualified(&meta.schema, &new_table_raw),
            meta,
            order,
        }
    }

    fn ordered_columns(&self) -> impl Iterator<Item = &'a ColumnInfo> + '_ {
        self.order.iter().map(|&i| &self.meta.columns[i])
    }

    fn temp_constraint_name(c: &ConstraintInfo) -> String {
        identifier_with_suffix(&c.name, TEMP_SUFFIX)
    }

    fn identity_sequence(&self, column: &str) -> Option<&'a SequenceInfo> {
        self.meta
            .sequences
            .iter()
            .find(|s| s.kind == SequenceKind::Identity && s.column == column)
    }

    /// Constraints created inline in `CREATE TABLE`.
    fn inline_constraints(&self) -> impl Iterator<Item = &'a ConstraintInfo> {
        self.meta.constraints.iter().filter(|c| match c.kind {
            ConstraintKind::PrimaryKey | ConstraintKind::Unique | ConstraintKind::Exclusion => true,
            // NOT VALID constraints would be silently marked valid inside
            // CREATE TABLE and then reject legacy rows during the copy.
            ConstraintKind::Check => c.validated,
            ConstraintKind::ForeignKey => c.validated && !c.self_referencing,
        })
    }

    /// Constraints added right after the copy, still `NOT VALID`.
    fn post_copy_constraints(&self) -> impl Iterator<Item = &'a ConstraintInfo> {
        self.meta.constraints.iter().filter(|c| match c.kind {
            ConstraintKind::Check => !c.validated,
            ConstraintKind::ForeignKey => !c.validated && !c.self_referencing,
            _ => false,
        })
    }

    fn header(&self, s: &mut Script, options: &GenerateOptions) {
        let m = self.meta;
        s.comment(&format!(
            "Column reorder migration for {}\n\
             Generated by pg-column-reorder. Review before running in production.\n\
             \n\
             The table is rebuilt in one transaction: data, constraints, indexes,\n\
             sequences, triggers, rules, policies, grants, comments and dependent\n\
             views are preserved.{}\n\
             \n\
             New column order:",
            self.table,
            if options.finish == Finish::Rollback {
                "\n\nDRY RUN: this script ends with ROLLBACK and changes nothing."
            } else {
                ""
            }
        ));
        let width = m.columns.iter().map(|c| c.name.len()).max().unwrap_or(0);
        for (pos, col) in self.ordered_columns().enumerate() {
            let moved = if usize::try_from(col.attnum).ok() == Some(pos + 1) {
                String::new()
            } else {
                format!("  (was #{})", col.attnum)
            };
            s.comment(&format!(
                "  {:>3}. {:<width$}  {}{}",
                pos + 1,
                col.name,
                col.data_type,
                moved
            ));
        }
    }

    // ---- step 3 ---------------------------------------------------------------

    fn drop_views(&self, s: &mut Script) {
        s.step(
            "3",
            "Drop dependent views (dependents first; recreated in step 15)",
        );
        let mut views: Vec<_> = self.meta.dependent_views.iter().collect();
        if views.is_empty() {
            s.nothing();
            return;
        }
        // Deepest dependents first; names only break ties deterministically.
        views.sort_by(|a, b| b.level.cmp(&a.level).then_with(|| a.name.cmp(&b.name)));
        for v in views {
            let kind = match v.kind {
                ViewKind::View => "VIEW",
                ViewKind::Materialized => "MATERIALIZED VIEW",
            };
            s.comment(&format!("dependency level {}", v.level));
            s.stmt(format!(
                "DROP {kind} {} RESTRICT",
                qualified(&v.name.schema, &v.name.name)
            ));
        }
    }

    // ---- step 4 ---------------------------------------------------------------

    fn column_definition(&self, col: &ColumnInfo) -> String {
        let mut def = format!("{} {}", quote_ident(&col.name), col.data_type);

        if let Some(c) = col.compression {
            match c {
                'p' => def.push_str(" COMPRESSION pglz"),
                'l' => def.push_str(" COMPRESSION lz4"),
                _ => {}
            }
        }
        if let Some(coll) = &col.collation {
            let _ = write!(def, " COLLATE {coll}");
        }

        if let Some(generated) = &col.generated {
            let kind = match generated.kind {
                GeneratedKind::Stored => "STORED",
                GeneratedKind::Virtual => "VIRTUAL",
            };
            let _ = write!(
                def,
                " GENERATED ALWAYS AS ({}) {kind}",
                generated.expression
            );
        } else if let Some(identity) = col.identity {
            let kind = match identity {
                IdentityKind::Always => "ALWAYS",
                IdentityKind::ByDefault => "BY DEFAULT",
            };
            let _ = write!(def, " GENERATED {kind} AS IDENTITY");
            if let Some(seq) = self.identity_sequence(&col.name) {
                let temp = identifier_with_suffix(&seq.name, TEMP_SUFFIX);
                let _ = write!(
                    def,
                    " (SEQUENCE NAME {} START WITH {} INCREMENT BY {} MINVALUE {} MAXVALUE {} CACHE {} {})",
                    qualified(&seq.schema, &temp),
                    seq.start,
                    seq.increment,
                    seq.min_value,
                    seq.max_value,
                    seq.cache,
                    if seq.cycle { "CYCLE" } else { "NO CYCLE" }
                );
            }
        } else if let Some(default) = &col.default_expr {
            let _ = write!(def, " DEFAULT {default}");
        }

        if col.not_null {
            match &col.not_null_constraint {
                // PG18+: keep the original constraint name.
                Some(nn) if nn.validated && !nn.no_inherit => {
                    let _ = write!(def, " CONSTRAINT {} NOT NULL", quote_ident(&nn.name));
                }
                // Added after the copy (see `copy_data`).
                Some(_) => {}
                None => def.push_str(" NOT NULL"),
            }
        }
        def
    }

    fn create_new_table(&self, s: &mut Script) {
        let m = self.meta;
        s.step(
            "4",
            &format!(
                "Create {} with the new column order and its table constraints",
                self.new_table
            ),
        );
        if m.constraints.iter().any(|c| c.kind.is_index_backed()) {
            s.comment(&format!(
                "PRIMARY KEY / UNIQUE / EXCLUDE constraints use temporary names (suffix {TEMP_SUFFIX})\n\
                 because their indexes would clash with the old table's; renamed in step 9."
            ));
        }

        let mut lines: Vec<String> = self
            .ordered_columns()
            .map(|c| self.column_definition(c))
            .collect();
        for c in self.inline_constraints() {
            let name = if c.kind.is_index_backed() {
                Self::temp_constraint_name(c)
            } else {
                c.name.clone()
            };
            lines.push(format!(
                "CONSTRAINT {} {}",
                quote_ident(&name),
                c.definition
            ));
        }

        let mut sql = format!(
            "CREATE {}TABLE {} (\n",
            if m.persistence == 'u' {
                "UNLOGGED "
            } else {
                ""
            },
            self.new_table
        );
        sql.push_str(
            &lines
                .iter()
                .map(|l| format!("    {l}"))
                .collect::<Vec<_>>()
                .join(",\n"),
        );
        sql.push_str("\n)");
        if let Some(am) = &m.access_method {
            let _ = write!(sql, "\nUSING {}", quote_ident(am));
        }
        if !m.options.is_empty() {
            let opts: Vec<_> = m.options.iter().map(|o| format_reloption(o)).collect();
            let _ = write!(sql, "\nWITH ({})", opts.join(", "));
        }
        if let Some(ts) = &m.tablespace {
            let _ = write!(sql, "\nTABLESPACE {}", quote_ident(ts));
        }
        s.stmt(sql);

        s.blank();
        s.comment("Same owner as the original table (also required to re-own serial sequences).");
        s.stmt(format!(
            "ALTER TABLE {} OWNER TO {}",
            self.new_table,
            quote_ident(&m.owner)
        ));

        // Per-column storage settings; must precede the copy to affect it.
        let mut col_settings = Vec::new();
        for col in self.ordered_columns() {
            let c = quote_ident(&col.name);
            if let Some(st) = col.storage {
                let storage = match st {
                    'p' => "PLAIN",
                    'e' => "EXTERNAL",
                    'm' => "MAIN",
                    'x' => "EXTENDED",
                    _ => continue,
                };
                col_settings.push(format!(
                    "ALTER TABLE {} ALTER COLUMN {c} SET STORAGE {storage}",
                    self.new_table
                ));
            }
            if let Some(target) = col.statistics_target {
                col_settings.push(format!(
                    "ALTER TABLE {} ALTER COLUMN {c} SET STATISTICS {target}",
                    self.new_table
                ));
            }
            let opts: Vec<_> = col
                .options
                .iter()
                .filter(|o| is_user_attribute_option(o))
                .map(|o| format_reloption(o))
                .collect();
            if !opts.is_empty() {
                col_settings.push(format!(
                    "ALTER TABLE {} ALTER COLUMN {c} SET ({})",
                    self.new_table,
                    opts.join(", ")
                ));
            }
        }
        if !col_settings.is_empty() {
            s.blank();
            s.comment("Column storage / statistics settings");
            for stmt in col_settings {
                s.stmt(stmt);
            }
        }
    }

    // ---- step 5 ---------------------------------------------------------------

    fn copy_data(&self, s: &mut Script, options: &GenerateOptions) {
        let m = self.meta;
        s.step("5", "Copy all rows into the new table");

        if m.force_row_security {
            s.comment(
                "FORCE ROW LEVEL SECURITY would filter the owner's SELECT below and lose rows.\n\
                 Lift it on the old table (which is dropped anyway); restored in step 12.",
            );
            s.stmt(format!(
                "ALTER TABLE {} NO FORCE ROW LEVEL SECURITY",
                self.table
            ));
        }

        let copied: Vec<String> = self
            .ordered_columns()
            .filter(|c| !c.is_generated())
            .map(|c| quote_ident(&c.name))
            .collect();
        let generated: Vec<&str> = self
            .ordered_columns()
            .filter(|c| c.is_generated())
            .map(|c| c.name.as_str())
            .collect();
        if !generated.is_empty() {
            s.comment(&format!(
                "Generated columns are recomputed, not copied: {}",
                generated.join(", ")
            ));
        }
        let overriding = self
            .ordered_columns()
            .any(|c| c.identity == Some(IdentityKind::Always) && !c.is_generated());
        if overriding {
            s.comment("OVERRIDING SYSTEM VALUE keeps existing GENERATED ALWAYS identity values.");
        }

        let col_list = copied
            .iter()
            .map(|c| format!("    {c}"))
            .collect::<Vec<_>>()
            .join(",\n");
        s.stmt(format!(
            "INSERT INTO {} (\n{col_list}\n){}\nSELECT\n{col_list}\nFROM {}",
            self.new_table,
            if overriding {
                "\nOVERRIDING SYSTEM VALUE"
            } else {
                ""
            },
            self.table
        ));

        if options.verify_row_count {
            s.blank();
            s.comment("Safety check: abort unless every row was copied.");
            let body = format!(
                "DECLARE\n    old_rows bigint;\n    new_rows bigint;\nBEGIN\n    \
                 SELECT count(*) INTO old_rows FROM {old};\n    \
                 SELECT count(*) INTO new_rows FROM {new};\n    \
                 IF old_rows <> new_rows THEN\n        \
                 RAISE EXCEPTION 'column reorder aborted: copied % of % rows', new_rows, old_rows;\n    \
                 END IF;\nEND\n",
                old = self.table,
                new = self.new_table
            );
            let tag = dollar_quote_tag(&body);
            s.stmt(format!("DO {tag}\n{body}{tag}"));
        }

        // NOT VALID constraints: re-added as NOT VALID so pre-existing rows
        // that never satisfied them don't abort the migration.
        let mut post: Vec<String> = self
            .post_copy_constraints()
            .map(|c| {
                format!(
                    "ALTER TABLE {} ADD CONSTRAINT {} {}",
                    self.new_table,
                    quote_ident(&c.name),
                    c.definition
                )
            })
            .collect();
        for col in self.ordered_columns() {
            if let (true, Some(nn)) = (col.not_null, &col.not_null_constraint)
                && (!nn.validated || nn.no_inherit)
            {
                post.push(format!(
                    "ALTER TABLE {} ADD CONSTRAINT {} NOT NULL {}{}{}",
                    self.new_table,
                    quote_ident(&nn.name),
                    quote_ident(&col.name),
                    if nn.no_inherit { " NO INHERIT" } else { "" },
                    if nn.validated { "" } else { " NOT VALID" }
                ));
            }
        }
        if !post.is_empty() {
            s.blank();
            s.comment("Constraints that are NOT VALID on the original table stay NOT VALID.");
            for stmt in post {
                s.stmt(stmt);
            }
        }

        let identity: Vec<_> = m
            .sequences
            .iter()
            .filter(|q| q.kind == SequenceKind::Identity)
            .collect();
        if !identity.is_empty() {
            s.blank();
            s.comment(
                "Carry identity sequence positions over before the old sequences are dropped.",
            );
            for q in identity {
                let temp = qualified(&q.schema, &identifier_with_suffix(&q.name, TEMP_SUFFIX));
                s.stmt(format!(
                    "SELECT pg_catalog.setval({}::regclass, last_value, is_called) FROM {}",
                    quote_literal(&temp),
                    qualified(&q.schema, &q.name)
                ));
            }
        }

        let serial: Vec<_> = m
            .sequences
            .iter()
            .filter(|q| q.kind == SequenceKind::Serial)
            .collect();
        if !serial.is_empty() {
            s.blank();
            s.comment(
                "Serial sequences are owned by the old table and would be dropped with it.\n\
                 Hand them to the new table instead (keeps their value, grants and name).",
            );
            for q in serial {
                s.stmt(format!(
                    "ALTER SEQUENCE {} OWNED BY {}.{}",
                    qualified(&q.schema, &q.name),
                    self.new_table,
                    quote_ident(&q.column)
                ));
            }
        }
    }

    // ---- step 6 ---------------------------------------------------------------

    fn drop_incoming_fks(&self, s: &mut Script) {
        s.step(
            "6",
            "Drop foreign keys on other tables that reference this table (recreated in step 11)",
        );
        if self.meta.incoming_foreign_keys.is_empty() {
            s.nothing();
            return;
        }
        for fk in &self.meta.incoming_foreign_keys {
            s.stmt(format!(
                "ALTER TABLE {} DROP CONSTRAINT {}",
                qualified(&fk.table.schema, &fk.table.name),
                quote_ident(&fk.name)
            ));
        }
    }

    // ---- step 9 ---------------------------------------------------------------

    fn rename_temporaries(&self, s: &mut Script) {
        s.step("9", "Restore original constraint and sequence names");
        let mut any = false;
        for c in self
            .meta
            .constraints
            .iter()
            .filter(|c| c.kind.is_index_backed())
        {
            any = true;
            s.stmt(format!(
                "ALTER TABLE {} RENAME CONSTRAINT {} TO {}",
                self.table,
                quote_ident(&Self::temp_constraint_name(c)),
                quote_ident(&c.name)
            ));
        }
        for q in self
            .meta
            .sequences
            .iter()
            .filter(|q| q.kind == SequenceKind::Identity)
        {
            any = true;
            s.stmt(format!(
                "ALTER SEQUENCE {} RENAME TO {}",
                qualified(&q.schema, &identifier_with_suffix(&q.name, TEMP_SUFFIX)),
                quote_ident(&q.name)
            ));
        }
        if !any {
            s.nothing();
        }
    }

    // ---- step 10 --------------------------------------------------------------

    fn index_statement(index: &IndexInfo) -> String {
        match &index.tablespace {
            Some(ts) => format!("{} TABLESPACE {}", index.definition, quote_ident(ts)),
            None => index.definition.clone(),
        }
    }

    fn recreate_indexes(&self, s: &mut Script) {
        let m = self.meta;
        s.step("10", "Recreate secondary indexes and extended statistics");
        let mut any = false;

        for idx in &m.indexes {
            any = true;
            if !idx.is_valid {
                s.comment(&format!(
                    "Skipped invalid index {} (left over from a failed CREATE INDEX CONCURRENTLY):\n  {}",
                    idx.name, idx.definition
                ));
                continue;
            }
            s.stmt(Self::index_statement(idx));
        }

        let clustered = m
            .constraints
            .iter()
            .filter(|c| c.index_clustered)
            .map(|c| c.name.as_str())
            .chain(
                m.indexes
                    .iter()
                    .filter(|i| i.is_clustered && i.is_valid)
                    .map(|i| i.name.as_str()),
            )
            .next();
        if let Some(name) = clustered {
            any = true;
            s.stmt(format!(
                "ALTER TABLE {} CLUSTER ON {}",
                self.table,
                quote_ident(name)
            ));
        }

        let replica = match m.replica_identity {
            'n' => Some("NOTHING".to_owned()),
            'f' => Some("FULL".to_owned()),
            'i' => m
                .constraints
                .iter()
                .filter(|c| c.index_replica_identity)
                .map(|c| c.name.as_str())
                .chain(
                    m.indexes
                        .iter()
                        .filter(|i| i.is_replica_identity)
                        .map(|i| i.name.as_str()),
                )
                .next()
                .map(|n| format!("USING INDEX {}", quote_ident(n))),
            _ => None,
        };
        if let Some(r) = replica {
            any = true;
            s.stmt(format!("ALTER TABLE {} REPLICA IDENTITY {r}", self.table));
        }

        for st in &m.statistics {
            any = true;
            s.stmt(&st.definition);
            if let Some(target) = st.statistics_target {
                s.stmt(format!(
                    "ALTER STATISTICS {} SET STATISTICS {target}",
                    qualified(&st.schema, &st.name)
                ));
            }
        }
        if !any {
            s.nothing();
        }
    }

    // ---- step 11 --------------------------------------------------------------

    fn recreate_foreign_keys(&self, s: &mut Script) {
        let m = self.meta;
        s.step("11", "Recreate foreign keys referencing this table");
        let mut any = false;
        for c in m.constraints.iter().filter(|c| c.self_referencing) {
            any = true;
            s.comment("self-referencing foreign key (must point at the new table)");
            s.stmt(format!(
                "ALTER TABLE {} ADD CONSTRAINT {} {}",
                self.table,
                quote_ident(&c.name),
                c.definition
            ));
        }
        for fk in &m.incoming_foreign_keys {
            any = true;
            let child = qualified(&fk.table.schema, &fk.table.name);
            s.stmt(format!(
                "ALTER TABLE {child} ADD CONSTRAINT {} {}",
                quote_ident(&fk.name),
                fk.definition
            ));
            if let Some(comment) = &fk.comment {
                s.stmt(format!(
                    "COMMENT ON CONSTRAINT {} ON {child} IS {}",
                    quote_ident(&fk.name),
                    quote_literal(comment)
                ));
            }
        }
        if !any {
            s.nothing();
        }
    }

    // ---- step 12 --------------------------------------------------------------

    fn trigger_enable_statement(table: &str, t: &TriggerInfo) -> Option<String> {
        let action = match t.enabled {
            'D' => "DISABLE TRIGGER",
            'R' => "ENABLE REPLICA TRIGGER",
            'A' => "ENABLE ALWAYS TRIGGER",
            _ => return None,
        };
        Some(format!(
            "ALTER TABLE {table} {action} {}",
            quote_ident(&t.name)
        ))
    }

    fn recreate_triggers_rules_policies(&self, s: &mut Script) {
        let m = self.meta;
        s.step(
            "12",
            "Recreate triggers, rules and row-level security policies",
        );
        let mut any = false;

        for t in &m.triggers {
            any = true;
            s.stmt(&t.definition);
            if let Some(stmt) = Self::trigger_enable_statement(&self.table, t) {
                s.stmt(stmt);
            }
            if let Some(comment) = &t.comment {
                s.stmt(format!(
                    "COMMENT ON TRIGGER {} ON {} IS {}",
                    quote_ident(&t.name),
                    self.table,
                    quote_literal(comment)
                ));
            }
        }

        for r in &m.rules {
            any = true;
            s.stmt(&r.definition);
            let action = match r.enabled {
                'D' => Some("DISABLE RULE"),
                'R' => Some("ENABLE REPLICA RULE"),
                'A' => Some("ENABLE ALWAYS RULE"),
                _ => None,
            };
            if let Some(action) = action {
                s.stmt(format!(
                    "ALTER TABLE {} {action} {}",
                    self.table,
                    quote_ident(&r.name)
                ));
            }
            if let Some(comment) = &r.comment {
                s.stmt(format!(
                    "COMMENT ON RULE {} ON {} IS {}",
                    quote_ident(&r.name),
                    self.table,
                    quote_literal(comment)
                ));
            }
        }

        for p in &m.policies {
            any = true;
            let command = match p.command {
                'r' => "SELECT",
                'a' => "INSERT",
                'w' => "UPDATE",
                'd' => "DELETE",
                _ => "ALL",
            };
            let roles = if p.roles.is_empty() {
                "PUBLIC".to_owned()
            } else {
                p.roles
                    .iter()
                    .map(|r| quote_role(r.as_deref()))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let mut sql = format!(
                "CREATE POLICY {} ON {} AS {} FOR {command} TO {roles}",
                quote_ident(&p.name),
                self.table,
                if p.permissive {
                    "PERMISSIVE"
                } else {
                    "RESTRICTIVE"
                }
            );
            if let Some(e) = &p.using_expr {
                let _ = write!(sql, " USING ({e})");
            }
            if let Some(e) = &p.check_expr {
                let _ = write!(sql, " WITH CHECK ({e})");
            }
            s.stmt(sql);
            if let Some(comment) = &p.comment {
                s.stmt(format!(
                    "COMMENT ON POLICY {} ON {} IS {}",
                    quote_ident(&p.name),
                    self.table,
                    quote_literal(comment)
                ));
            }
        }

        if m.row_security {
            any = true;
            s.stmt(format!(
                "ALTER TABLE {} ENABLE ROW LEVEL SECURITY",
                self.table
            ));
        }
        if m.force_row_security {
            any = true;
            s.stmt(format!(
                "ALTER TABLE {} FORCE ROW LEVEL SECURITY",
                self.table
            ));
        }
        if !any {
            s.nothing();
        }
    }

    // ---- step 13 --------------------------------------------------------------

    fn sync_sequences(&self, s: &mut Script) {
        s.step("13", "Sync owned sequences with the copied data");
        if self.meta.sequences.is_empty() {
            s.nothing();
            return;
        }
        s.comment(
            "Only ever moves a sequence forward (never below its current position),\n\
             so it is safe to run even when nothing changed.",
        );
        for q in &self.meta.sequences {
            let seq = qualified(&q.schema, &q.name);
            let col = quote_ident(&q.column);
            let (pick, agg, cmp) = if q.increment < 0 {
                ("LEAST", "MIN", "<=")
            } else {
                ("GREATEST", "MAX", ">=")
            };
            s.stmt(format!(
                "SELECT pg_catalog.setval({lit}::regclass, s.target, s.called)\n\
                 FROM (\n    \
                 SELECT {pick}(d.extreme, q.last_value) AS target,\n           \
                 (d.extreme IS NOT NULL AND d.extreme {cmp} q.last_value) OR q.is_called AS called\n    \
                 FROM (SELECT {agg}({col})::bigint AS extreme FROM {table}) d,\n         \
                 {seq} q\n\
                 ) s",
                lit = quote_literal(&seq),
                table = self.table,
            ));
        }
    }

    // ---- step 14 --------------------------------------------------------------

    fn grant_statements(object: &str, grants: &[GrantInfo]) -> Vec<String> {
        // (grantee, grantable) -> privileges, in a stable order.
        let mut grouped: BTreeMap<(String, bool), Vec<&str>> = BTreeMap::new();
        for g in grants {
            grouped
                .entry((quote_role(g.grantee.as_deref()), g.grantable))
                .or_default()
                .push(&g.privilege);
        }
        grouped
            .into_iter()
            .map(|((grantee, grantable), mut privs)| {
                privs.sort_unstable();
                privs.dedup();
                format!(
                    "GRANT {} ON {object} TO {grantee}{}",
                    privs.join(", "),
                    if grantable { " WITH GRANT OPTION" } else { "" }
                )
            })
            .collect()
    }

    fn column_grant_statements(table: &str, grants: &[ColumnGrant]) -> Vec<String> {
        // (grantee, privilege, grantable) -> columns
        let mut grouped: BTreeMap<(String, String, bool), Vec<String>> = BTreeMap::new();
        for g in grants {
            grouped
                .entry((
                    quote_role(g.grant.grantee.as_deref()),
                    g.grant.privilege.clone(),
                    g.grant.grantable,
                ))
                .or_default()
                .push(quote_ident(&g.column));
        }
        grouped
            .into_iter()
            .map(|((grantee, privilege, grantable), cols)| {
                format!(
                    "GRANT {privilege} ({}) ON TABLE {table} TO {grantee}{}",
                    cols.join(", "),
                    if grantable { " WITH GRANT OPTION" } else { "" }
                )
            })
            .collect()
    }

    fn reapply_privileges_and_comments(&self, s: &mut Script) {
        let m = self.meta;
        s.step(
            "14",
            "Reapply privileges, comments and publication membership",
        );
        let mut any = false;

        for stmt in Self::grant_statements(&format!("TABLE {}", self.table), &m.grants) {
            any = true;
            s.stmt(stmt);
        }
        for stmt in Self::column_grant_statements(&self.table, &m.column_grants) {
            any = true;
            s.stmt(stmt);
        }

        if let Some(c) = &m.comment {
            any = true;
            s.stmt(format!(
                "COMMENT ON TABLE {} IS {}",
                self.table,
                quote_literal(c)
            ));
        }
        for col in self.ordered_columns() {
            if let Some(c) = &col.comment {
                any = true;
                s.stmt(format!(
                    "COMMENT ON COLUMN {}.{} IS {}",
                    self.table,
                    quote_ident(&col.name),
                    quote_literal(c)
                ));
            }
        }
        for con in &m.constraints {
            if let Some(c) = &con.comment {
                any = true;
                s.stmt(format!(
                    "COMMENT ON CONSTRAINT {} ON {} IS {}",
                    quote_ident(&con.name),
                    self.table,
                    quote_literal(c)
                ));
            }
        }
        for idx in m.indexes.iter().filter(|i| i.is_valid) {
            if let Some(c) = &idx.comment {
                any = true;
                s.stmt(format!(
                    "COMMENT ON INDEX {} IS {}",
                    qualified(&m.schema, &idx.name),
                    quote_literal(c)
                ));
            }
        }
        for st in &m.statistics {
            if let Some(c) = &st.comment {
                any = true;
                s.stmt(format!(
                    "COMMENT ON STATISTICS {} IS {}",
                    qualified(&st.schema, &st.name),
                    quote_literal(c)
                ));
            }
        }

        for p in &m.publications {
            any = true;
            let mut sql = format!(
                "ALTER PUBLICATION {} ADD TABLE ONLY {}",
                quote_ident(&p.publication),
                self.table
            );
            if !p.columns.is_empty() {
                let cols: Vec<_> = p.columns.iter().map(|c| quote_ident(c)).collect();
                let _ = write!(sql, " ({})", cols.join(", "));
            }
            if let Some(filter) = &p.row_filter {
                let _ = write!(sql, " WHERE ({filter})");
            }
            s.stmt(sql);
        }

        if !any {
            s.nothing();
        }
    }

    // ---- step 15 --------------------------------------------------------------

    fn recreate_views(&self, s: &mut Script) {
        s.step("15", "Recreate dependent views (dependencies first)");
        let mut views: Vec<_> = self.meta.dependent_views.iter().collect();
        if views.is_empty() {
            s.nothing();
            return;
        }
        views.sort_by(|a, b| a.level.cmp(&b.level).then_with(|| a.name.cmp(&b.name)));

        for v in views {
            let name = qualified(&v.name.schema, &v.name.name);
            let body = v.definition.trim();
            let body = body.strip_suffix(';').unwrap_or(body).trim_end();
            let with = if v.options.is_empty() {
                String::new()
            } else {
                let opts: Vec<_> = v.options.iter().map(|o| format_reloption(o)).collect();
                format!(" WITH ({})", opts.join(", "))
            };
            let (kind, ddl) = match v.kind {
                ViewKind::View => ("VIEW", format!("CREATE VIEW {name}{with} AS\n{body}")),
                ViewKind::Materialized => {
                    let ts = v
                        .tablespace
                        .as_ref()
                        .map(|t| format!(" TABLESPACE {}", quote_ident(t)))
                        .unwrap_or_default();
                    (
                        "MATERIALIZED VIEW",
                        format!(
                            "CREATE MATERIALIZED VIEW {name}{with}{ts} AS\n{body}\nWITH {}DATA",
                            if v.populated { "" } else { "NO " }
                        ),
                    )
                }
            };
            s.blank();
            s.comment(&format!("{} (dependency level {})", v.name, v.level));
            s.stmt(ddl);
            s.stmt(format!(
                "ALTER {kind} {name} OWNER TO {}",
                quote_ident(&v.owner)
            ));
            for stmt in Self::grant_statements(&format!("TABLE {name}"), &v.grants) {
                s.stmt(stmt);
            }
            if let Some(c) = &v.comment {
                s.stmt(format!("COMMENT ON {kind} {name} IS {}", quote_literal(c)));
            }
            for (col, c) in &v.column_comments {
                s.stmt(format!(
                    "COMMENT ON COLUMN {name}.{} IS {}",
                    quote_ident(col),
                    quote_literal(c)
                ));
            }
            for idx in v.indexes.iter().filter(|i| i.is_valid) {
                s.stmt(Self::index_statement(idx));
                if let Some(c) = &idx.comment {
                    s.stmt(format!(
                        "COMMENT ON INDEX {} IS {}",
                        qualified(&v.name.schema, &idx.name),
                        quote_literal(c)
                    ));
                }
                if idx.is_clustered {
                    s.stmt(format!(
                        "ALTER MATERIALIZED VIEW {name} CLUSTER ON {}",
                        quote_ident(&idx.name)
                    ));
                }
            }
            for t in &v.triggers {
                s.stmt(&t.definition);
                if let Some(stmt) = Self::trigger_enable_statement(&name, t) {
                    s.stmt(stmt);
                }
            }
        }
    }
}

/// Name of the temporary table the script creates (exposed for the UI).
pub fn new_table_name(meta: &TableMetadata) -> String {
    identifier_with_suffix(&meta.name, NEW_TABLE_SUFFIX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;

    fn constraint(name: &str, kind: ConstraintKind, def: &str, cols: &[&str]) -> ConstraintInfo {
        ConstraintInfo {
            name: name.into(),
            kind,
            definition: def.into(),
            validated: true,
            columns: cols.iter().map(|c| c.to_string()).collect(),
            self_referencing: false,
            comment: None,
            index_clustered: false,
            index_replica_identity: false,
        }
    }

    /// `public.users(id bigint identity PK, email text unique, "order" int, created_at)`
    fn users_table() -> TableMetadata {
        let mut t = TableMetadata::empty("public", "users");
        let mut id = ColumnInfo::simple(1, "id", "bigint");
        id.not_null = true;
        id.identity = Some(IdentityKind::Always);
        let mut email = ColumnInfo::simple(2, "email", "text");
        email.not_null = true;
        email.comment = Some("user's e-mail".into());
        let order = ColumnInfo::simple(3, "order", "integer");
        let mut created = ColumnInfo::simple(4, "created_at", "timestamp with time zone");
        created.default_expr = Some("now()".into());
        t.columns = vec![id, email, order, created];
        t.constraints = vec![
            constraint(
                "users_pkey",
                ConstraintKind::PrimaryKey,
                "PRIMARY KEY (id)",
                &["id"],
            ),
            constraint(
                "users_email_key",
                ConstraintKind::Unique,
                "UNIQUE (email)",
                &["email"],
            ),
        ];
        t.sequences = vec![SequenceInfo {
            schema: "public".into(),
            name: "users_id_seq".into(),
            column: "id".into(),
            kind: SequenceKind::Identity,
            data_type: "bigint".into(),
            start: 1,
            increment: 1,
            min_value: 1,
            max_value: i64::MAX,
            cache: 1,
            cycle: false,
        }];
        t
    }

    fn script(t: &TableMetadata, order: &[usize]) -> String {
        generate_migration(t, order, &GenerateOptions::default()).expect("generate")
    }

    /// Byte offset of `needle`, panicking with context when missing.
    fn pos(sql: &str, needle: &str) -> usize {
        sql.find(needle)
            .unwrap_or_else(|| panic!("missing `{needle}` in:\n{sql}"))
    }

    fn assert_in_order(sql: &str, needles: &[&str]) {
        let positions: Vec<_> = needles.iter().map(|n| pos(sql, n)).collect();
        for w in positions.windows(2).zip(needles.windows(2)) {
            assert!(
                w.0[0] < w.0[1],
                "`{}` must come before `{}`",
                w.1[0],
                w.1[1]
            );
        }
    }

    #[test]
    fn steps_follow_required_order() {
        let mut t = users_table();
        t.incoming_foreign_keys.push(IncomingForeignKey {
            name: "orders_user_fk".into(),
            table: QualifiedName::new("sales", "orders"),
            definition: "FOREIGN KEY (user_id) REFERENCES public.users(id)".into(),
            comment: None,
        });
        t.indexes.push(IndexInfo {
            name: "users_created_idx".into(),
            definition: "CREATE INDEX users_created_idx ON public.users USING btree (created_at)"
                .into(),
            tablespace: None,
            is_clustered: false,
            is_replica_identity: false,
            is_valid: true,
            comment: None,
        });
        t.triggers.push(TriggerInfo {
            name: "audit".into(),
            definition: "CREATE TRIGGER audit AFTER INSERT ON public.users FOR EACH ROW EXECUTE FUNCTION public.audit()".into(),
            enabled: 'O',
            comment: None,
        });
        t.grants.push(GrantInfo {
            grantee: Some("app".into()),
            privilege: "SELECT".into(),
            grantable: false,
        });
        t.dependent_views.push(ViewDependency {
            name: QualifiedName::new("public", "active_users"),
            kind: ViewKind::View,
            level: 1,
            definition: " SELECT id, email\n   FROM public.users;".into(),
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

        let sql = script(&t, &[0, 3, 1, 2]);
        assert_in_order(
            &sql,
            &[
                "BEGIN;",
                "LOCK TABLE public.users IN ACCESS EXCLUSIVE MODE;",
                "DROP VIEW public.active_users RESTRICT;",
                "CREATE TABLE public.users__reorder_new (",
                "INSERT INTO public.users__reorder_new",
                "ALTER TABLE sales.orders DROP CONSTRAINT orders_user_fk;",
                "DROP TABLE public.users RESTRICT;",
                "ALTER TABLE public.users__reorder_new RENAME TO users;",
                "RENAME CONSTRAINT users_pkey__reorder_tmp TO users_pkey;",
                "CREATE INDEX users_created_idx",
                "ALTER TABLE sales.orders ADD CONSTRAINT orders_user_fk FOREIGN KEY",
                "CREATE TRIGGER audit",
                "SELECT pg_catalog.setval('public.users_id_seq'::regclass",
                "GRANT SELECT ON TABLE public.users TO app;",
                "COMMENT ON COLUMN public.users.email IS 'user''s e-mail';",
                "CREATE VIEW public.active_users AS",
                "COMMIT;",
            ],
        );
        assert!(
            !sql.lines()
                .filter(|l| !l.starts_with("--"))
                .any(|l| l.contains("CASCADE")),
            "must never cascade:\n{sql}"
        );
    }

    #[test]
    fn columns_are_created_and_copied_in_new_order() {
        let t = users_table();
        let sql = script(&t, &[3, 2, 1, 0]);
        let create = &sql[pos(&sql, "CREATE TABLE")..];
        assert_in_order(
            create,
            &[
                "created_at timestamp",
                "\"order\" integer",
                "email text",
                "id bigint",
            ],
        );
        // INSERT and SELECT use the same (new) order and quote the keyword.
        let insert = &sql[pos(&sql, "INSERT INTO")..pos(&sql, "FROM public.users;")];
        assert!(insert.contains(
            "    created_at,\n    \"order\",\n    email,\n    id\n)\nOVERRIDING SYSTEM VALUE\nSELECT\n    created_at,\n    \"order\",\n    email,\n    id\n"
        ), "{insert}");
    }

    #[test]
    fn identity_sequences_use_temporary_names_and_keep_position() {
        let sql = script(&users_table(), &[0, 1, 2, 3]);
        assert!(sql.contains(
            "id bigint GENERATED ALWAYS AS IDENTITY (SEQUENCE NAME public.users_id_seq__reorder_tmp START WITH 1 INCREMENT BY 1 MINVALUE 1 MAXVALUE 9223372036854775807 CACHE 1 NO CYCLE) NOT NULL"
        ), "{sql}");
        assert_in_order(
            &sql,
            &[
                "SELECT pg_catalog.setval('public.users_id_seq__reorder_tmp'::regclass, last_value, is_called) FROM public.users_id_seq;",
                "DROP TABLE public.users",
                "ALTER SEQUENCE public.users_id_seq__reorder_tmp RENAME TO users_id_seq;",
            ],
        );
    }

    #[test]
    fn serial_sequences_are_reowned_before_drop() {
        let mut t = TableMetadata::empty("public", "items");
        let mut id = ColumnInfo::simple(1, "id", "integer");
        id.not_null = true;
        id.default_expr = Some("nextval('public.items_id_seq'::regclass)".into());
        t.columns = vec![id, ColumnInfo::simple(2, "name", "text")];
        t.sequences = vec![SequenceInfo {
            schema: "public".into(),
            name: "items_id_seq".into(),
            column: "id".into(),
            kind: SequenceKind::Serial,
            data_type: "integer".into(),
            start: 1,
            increment: 1,
            min_value: 1,
            max_value: i32::MAX as i64,
            cache: 1,
            cycle: false,
        }];
        let sql = script(&t, &[1, 0]);
        assert!(
            sql.contains("id integer DEFAULT nextval('public.items_id_seq'::regclass) NOT NULL")
        );
        assert_in_order(
            &sql,
            &[
                "ALTER SEQUENCE public.items_id_seq OWNED BY public.items__reorder_new.id;",
                "DROP TABLE public.items RESTRICT;",
                "GREATEST(d.extreme, q.last_value)",
            ],
        );
        assert!(!sql.contains("OVERRIDING SYSTEM VALUE"));
    }

    #[test]
    fn descending_sequences_sync_downwards() {
        let mut t = TableMetadata::empty("public", "t");
        t.columns = vec![ColumnInfo::simple(1, "id", "bigint")];
        t.sequences = vec![SequenceInfo {
            schema: "public".into(),
            name: "t_id_seq".into(),
            column: "id".into(),
            kind: SequenceKind::Serial,
            data_type: "bigint".into(),
            start: -1,
            increment: -1,
            min_value: i64::MIN,
            max_value: -1,
            cache: 1,
            cycle: false,
        }];
        let sql = script(&t, &[0]);
        assert!(sql.contains("LEAST(d.extreme, q.last_value)"));
        assert!(sql.contains("SELECT MIN(id)::bigint"));
    }

    #[test]
    fn composite_keys_and_reserved_words_are_quoted() {
        let mut t = TableMetadata::empty("Sales Data", "order");
        t.columns = vec![
            ColumnInfo::simple(1, "user", "integer"),
            ColumnInfo::simple(2, "Group", "integer"),
            ColumnInfo::simple(3, "select", "text"),
        ];
        t.constraints = vec![constraint(
            "order_pkey",
            ConstraintKind::PrimaryKey,
            "PRIMARY KEY (\"user\", \"Group\")",
            &["user", "Group"],
        )];
        let sql = script(&t, &[2, 1, 0]);
        assert!(sql.contains("LOCK TABLE \"Sales Data\".\"order\" IN ACCESS EXCLUSIVE MODE;"));
        assert!(sql.contains("CREATE TABLE \"Sales Data\".order__reorder_new ("));
        assert!(sql.contains("    \"select\" text,\n    \"Group\" integer,\n    \"user\" integer,\n    CONSTRAINT order_pkey__reorder_tmp PRIMARY KEY (\"user\", \"Group\")\n)"));
        assert!(sql.contains("ALTER TABLE \"Sales Data\".order__reorder_new RENAME TO \"order\";"));
        assert!(sql.contains("ALTER TABLE \"Sales Data\".\"order\" RENAME CONSTRAINT order_pkey__reorder_tmp TO order_pkey;"));
    }

    #[test]
    fn self_referencing_fk_is_added_after_rename() {
        let mut t = TableMetadata::empty("public", "nodes");
        let mut id = ColumnInfo::simple(1, "id", "integer");
        id.not_null = true;
        t.columns = vec![id, ColumnInfo::simple(2, "parent_id", "integer")];
        let mut fk = constraint(
            "nodes_parent_fk",
            ConstraintKind::ForeignKey,
            "FOREIGN KEY (parent_id) REFERENCES public.nodes(id)",
            &["parent_id"],
        );
        fk.self_referencing = true;
        t.constraints = vec![
            constraint(
                "nodes_pkey",
                ConstraintKind::PrimaryKey,
                "PRIMARY KEY (id)",
                &["id"],
            ),
            fk,
        ];
        let sql = script(&t, &[1, 0]);
        let create = &sql[pos(&sql, "CREATE TABLE")..pos(&sql, "INSERT INTO")];
        assert!(
            !create.contains("nodes_parent_fk"),
            "self FK must not point at the old table"
        );
        assert_in_order(
            &sql,
            &[
                "RENAME TO nodes;",
                "RENAME CONSTRAINT nodes_pkey__reorder_tmp TO nodes_pkey;",
                "ALTER TABLE public.nodes ADD CONSTRAINT nodes_parent_fk FOREIGN KEY (parent_id) REFERENCES public.nodes(id);",
            ],
        );
    }

    #[test]
    fn not_valid_constraints_are_added_after_copy() {
        let mut t = TableMetadata::empty("public", "t");
        t.columns = vec![
            ColumnInfo::simple(1, "a", "integer"),
            ColumnInfo::simple(2, "b", "integer"),
        ];
        let mut chk = constraint(
            "a_positive",
            ConstraintKind::Check,
            "CHECK ((a > 0)) NOT VALID",
            &["a"],
        );
        chk.validated = false;
        let mut fk = constraint(
            "b_fk",
            ConstraintKind::ForeignKey,
            "FOREIGN KEY (b) REFERENCES public.o(id) NOT VALID",
            &["b"],
        );
        fk.validated = false;
        t.constraints = vec![chk, fk];
        let sql = script(&t, &[1, 0]);
        let create = &sql[pos(&sql, "CREATE TABLE")..pos(&sql, "INSERT INTO")];
        assert!(!create.contains("a_positive") && !create.contains("b_fk"));
        assert_in_order(
            &sql,
            &[
                "INSERT INTO",
                "ADD CONSTRAINT a_positive CHECK ((a > 0)) NOT VALID;",
                "ADD CONSTRAINT b_fk FOREIGN KEY (b) REFERENCES public.o(id) NOT VALID;",
                "DROP TABLE",
            ],
        );
    }

    #[test]
    fn generated_columns_are_recomputed_not_copied() {
        let mut t = TableMetadata::empty("public", "t");
        let mut total = ColumnInfo::simple(2, "total", "integer");
        total.generated = Some(GeneratedColumn {
            kind: GeneratedKind::Stored,
            expression: "(qty * 2)".into(),
        });
        t.columns = vec![ColumnInfo::simple(1, "qty", "integer"), total];
        let sql = script(&t, &[1, 0]);
        assert!(sql.contains("total integer GENERATED ALWAYS AS ((qty * 2)) STORED"));
        let insert = &sql[pos(&sql, "INSERT INTO")..pos(&sql, "FROM public.t;")];
        assert!(!insert.contains("total"), "{insert}");
    }

    #[test]
    fn pg18_not_null_constraint_names_are_kept() {
        let mut t = TableMetadata::empty("public", "t");
        let mut a = ColumnInfo::simple(1, "a", "integer");
        a.not_null = true;
        a.not_null_constraint = Some(NotNullConstraint {
            name: "a_required".into(),
            validated: true,
            no_inherit: false,
        });
        t.columns = vec![a, ColumnInfo::simple(2, "b", "text")];
        let sql = script(&t, &[1, 0]);
        assert!(sql.contains("a integer CONSTRAINT a_required NOT NULL"));
    }

    #[test]
    fn force_rls_is_lifted_for_copy_and_restored() {
        let mut t = TableMetadata::empty("public", "t");
        t.columns = vec![ColumnInfo::simple(1, "a", "integer")];
        t.row_security = true;
        t.force_row_security = true;
        let sql = script(&t, &[0]);
        assert_in_order(
            &sql,
            &[
                "ALTER TABLE public.t NO FORCE ROW LEVEL SECURITY;",
                "INSERT INTO",
                "ALTER TABLE public.t ENABLE ROW LEVEL SECURITY;",
                "ALTER TABLE public.t FORCE ROW LEVEL SECURITY;",
            ],
        );
    }

    #[test]
    fn views_drop_deepest_first_and_recreate_shallowest_first() {
        let mut t = TableMetadata::empty("public", "t");
        t.columns = vec![ColumnInfo::simple(1, "a", "integer")];
        let view = |name: &str, level, kind| ViewDependency {
            name: QualifiedName::new("public", name),
            kind,
            level,
            definition: format!(" SELECT a FROM public.{name}_src;"),
            owner: "postgres".into(),
            options: vec![],
            tablespace: None,
            populated: true,
            comment: None,
            column_comments: vec![],
            grants: vec![],
            indexes: vec![],
            triggers: vec![],
        };
        t.dependent_views = vec![
            view("v1", 1, ViewKind::View),
            view("mv2", 2, ViewKind::Materialized),
        ];
        let sql = script(&t, &[0]);
        assert_in_order(
            &sql,
            &[
                "DROP MATERIALIZED VIEW public.mv2",
                "DROP VIEW public.v1",
                "CREATE TABLE",
                "CREATE VIEW public.v1 AS",
                "CREATE MATERIALIZED VIEW public.mv2 AS\nSELECT a FROM public.mv2_src\nWITH DATA;",
            ],
        );
    }

    #[test]
    fn dry_run_ends_with_rollback() {
        let t = users_table();
        let opts = GenerateOptions {
            finish: Finish::Rollback,
            verify_row_count: true,
        };
        let sql = generate_migration(&t, &[0, 1, 2, 3], &opts).unwrap();
        assert!(sql.trim_end().ends_with("ROLLBACK;"));
        assert!(!sql.contains("COMMIT;"));
    }

    #[test]
    fn row_count_check_can_be_disabled() {
        let t = users_table();
        let with = script(&t, &[0, 1, 2, 3]);
        assert!(with.contains("DO $reorder$"));
        let opts = GenerateOptions {
            finish: Finish::Commit,
            verify_row_count: false,
        };
        let without = generate_migration(&t, &[0, 1, 2, 3], &opts).unwrap();
        assert!(!without.contains("DO $reorder$"));
    }

    #[test]
    fn output_is_deterministic() {
        let t = users_table();
        assert_eq!(script(&t, &[2, 0, 3, 1]), script(&t, &[2, 0, 3, 1]));
    }

    #[test]
    fn grants_are_grouped_per_grantee() {
        let mut t = users_table();
        t.grants = vec![
            GrantInfo {
                grantee: Some("app".into()),
                privilege: "UPDATE".into(),
                grantable: false,
            },
            GrantInfo {
                grantee: Some("app".into()),
                privilege: "SELECT".into(),
                grantable: false,
            },
            GrantInfo {
                grantee: None,
                privilege: "SELECT".into(),
                grantable: false,
            },
            GrantInfo {
                grantee: Some("Admin Role".into()),
                privilege: "DELETE".into(),
                grantable: true,
            },
        ];
        t.column_grants = vec![
            ColumnGrant {
                column: "email".into(),
                grant: GrantInfo {
                    grantee: Some("auditor".into()),
                    privilege: "SELECT".into(),
                    grantable: false,
                },
            },
            ColumnGrant {
                column: "order".into(),
                grant: GrantInfo {
                    grantee: Some("auditor".into()),
                    privilege: "SELECT".into(),
                    grantable: false,
                },
            },
        ];
        let sql = script(&t, &[0, 1, 2, 3]);
        assert!(sql.contains("GRANT SELECT, UPDATE ON TABLE public.users TO app;"));
        assert!(sql.contains("GRANT SELECT ON TABLE public.users TO PUBLIC;"));
        assert!(
            sql.contains("GRANT DELETE ON TABLE public.users TO \"Admin Role\" WITH GRANT OPTION;")
        );
        assert!(sql.contains("GRANT SELECT (email, \"order\") ON TABLE public.users TO auditor;"));
    }

    #[test]
    fn invalid_orders_are_rejected() {
        let t = users_table();
        let opts = GenerateOptions::default();
        assert!(matches!(
            generate_migration(&t, &[0, 1, 2], &opts),
            Err(GenerateError::InvalidOrder(_))
        ));
        assert!(matches!(
            generate_migration(&t, &[0, 1, 2, 2], &opts),
            Err(GenerateError::InvalidOrder(_))
        ));
        assert!(matches!(
            generate_migration(&t, &[0, 1, 2, 9], &opts),
            Err(GenerateError::InvalidOrder(_))
        ));
    }

    #[test]
    fn partitioned_and_inherited_tables_are_refused() {
        let mut t = users_table();
        t.relkind = 'p';
        assert!(matches!(
            generate_migration(&t, &[0, 1, 2, 3], &GenerateOptions::default()),
            Err(GenerateError::Unsupported(_))
        ));
        let mut t = users_table();
        t.has_inheritance_children = true;
        assert!(unsupported_reason(&t).is_some());
    }

    #[test]
    fn table_storage_options_are_preserved() {
        let mut t = TableMetadata::empty("public", "t");
        t.columns = vec![ColumnInfo::simple(1, "a", "text")];
        t.persistence = 'u';
        t.options = vec![
            "fillfactor=70".into(),
            "toast.autovacuum_enabled=false".into(),
        ];
        t.columns[0].storage = Some('e');
        t.columns[0].options = vec!["pg_attver=123".into(), "n_distinct=-0.5".into()];
        t.columns[0].compression = Some('l');
        t.columns[0].collation = Some("pg_catalog.\"C\"".into());
        let sql = script(&t, &[0]);
        assert!(sql.contains("CREATE UNLOGGED TABLE public.t__reorder_new (\n    a text COMPRESSION lz4 COLLATE pg_catalog.\"C\"\n)\nWITH (fillfactor = '70', toast.autovacuum_enabled = 'false');"));
        assert!(
            sql.contains("ALTER TABLE public.t__reorder_new ALTER COLUMN a SET STORAGE EXTERNAL;")
        );
        assert!(sql.contains(
            "ALTER TABLE public.t__reorder_new ALTER COLUMN a SET (n_distinct = '-0.5');"
        ));
        assert!(
            !sql.contains("pg_attver"),
            "server-managed options are not replayed"
        );
    }
}
