//! Restore script for a cascade delete: `INSERT` statements that put the
//! deleted rows back, parents before children, then `UPDATE` statements that
//! give the rows the purge detached (`SET NULL` / `SET DEFAULT`) their
//! foreign-key values back.
//!
//! Values are captured as their text representation (UTC, DateStyle `ISO, YMD`,
//! IntervalStyle `postgres`, full float precision, hex `bytea`) and written
//! as quoted literals, which PostgreSQL converts to each column's type on
//! insert, so every type with an input function round-trips.
//!
//! Ordering: tables are inserted in the reverse of the purge's delete order.
//! The foreign keys the plan ignored for that order are handled the way the
//! purge handled them: cycle-break columns are inserted as `NULL` and set
//! afterwards, deferred constraints are deferred again (`SET CONSTRAINTS ALL
//! DEFERRED`), and a self-referencing table is inserted in one statement
//! (foreign-key checks run at the end of the statement).

use std::fmt::Write as _;

use super::ident::{quote_ident, quote_literal};
use super::purge_generator::RESTORE_DELETED_TAG;
use crate::model::purge::{FkGraph, PurgePlan, PurgeStep, Severity, UpdateReason};

/// Rows per `INSERT` statement (tables without a self-reference).
pub const INSERT_BATCH: usize = 100;

/// A column of a table in the restore script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreColumn {
    pub name: String,
    /// `GENERATED ALWAYS AS (...) STORED`: computed again, never inserted.
    pub generated: bool,
    /// `GENERATED ALWAYS AS IDENTITY`: needs `OVERRIDING SYSTEM VALUE`.
    pub identity_always: bool,
}

/// One captured row: every column's text, `None` for `NULL`.
pub type RestoreRow = Vec<Option<String>>;

/// The captured rows of one affected table.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RestoreTable {
    pub node: usize,
    pub columns: Vec<RestoreColumn>,
    /// Rows the purge deletes.
    pub deleted: Vec<RestoreRow>,
    /// Rows an `UPDATE` step changes (and that are not deleted): edge index
    /// and the row as it is before the purge.
    pub updated: Vec<(usize, RestoreRow)>,
}

impl RestoreTable {
    /// Sort captured rows from a [`super::purge_generator::restore_rows_sql`]
    /// result: tag first, then the columns.
    pub fn push_row(&mut self, tag: &str, values: RestoreRow) -> Result<(), String> {
        if tag == RESTORE_DELETED_TAG {
            self.deleted.push(values);
            return Ok(());
        }
        let edge = tag
            .strip_prefix('u')
            .and_then(|e| e.parse().ok())
            .ok_or_else(|| format!("unexpected row tag {tag:?}"))?;
        self.updated.push((edge, values));
        Ok(())
    }

    fn value(&self, row: &RestoreRow, column: &str) -> Option<String> {
        self.columns
            .iter()
            .position(|c| c.name == column)
            .and_then(|i| row.get(i).cloned().flatten())
    }

    fn row_count(&self) -> usize {
        self.deleted.len() + self.updated.len()
    }
}

/// The columns of a table (by `pg_class` oid), in column order: name,
/// `attidentity`, `attgenerated`.
pub fn columns_sql(oid: u32) -> String {
    format!(
        "SELECT a.attname::text, a.attidentity::text, a.attgenerated::text\n\
         FROM pg_catalog.pg_attribute AS a\n\
         WHERE a.attrelid = {oid} AND a.attnum > 0 AND NOT a.attisdropped\n\
         ORDER BY a.attnum"
    )
}

/// Session settings for capturing values as unambiguous text.
pub const CAPTURE_SETTINGS: &str = "SET LOCAL TimeZone = 'UTC'; \
     SET LOCAL DateStyle = 'ISO, YMD'; \
     SET LOCAL IntervalStyle = 'postgres'; \
     SET LOCAL extra_float_digits = 3; \
     SET LOCAL bytea_output = 'hex'";

/// Context for the script's header comment.
#[derive(Debug, Clone, Default)]
pub struct RestoreHeader {
    pub database: String,
    pub filter: String,
    /// When the rows were captured.
    pub captured: String,
}

/// Tables in insert order: the reverse of the purge's delete order.
pub fn insert_order(plan: &PurgePlan) -> Vec<usize> {
    let mut order: Vec<usize> = plan
        .steps
        .iter()
        .filter_map(|s| match s {
            PurgeStep::Delete { node } => Some(*node),
            _ => None,
        })
        .collect();
    order.reverse();
    order
}

/// Edges whose columns are inserted as `NULL` and set afterwards.
fn cycle_breaks(plan: &PurgePlan) -> Vec<usize> {
    plan.steps
        .iter()
        .filter_map(|s| match s {
            PurgeStep::Update {
                edge,
                reason: UpdateReason::CycleBreak,
            } => Some(*edge),
            _ => None,
        })
        .collect()
}

fn literal(value: &Option<String>) -> String {
    match value {
        Some(v) => quote_literal(v),
        None => "NULL".into(),
    }
}

/// `WHERE` condition finding `row` again: its key, or for tables without
/// one, every column compared as text, except `changed` (the columns the
/// purge set), which must be `NULL` when `changed_to_null`.
fn row_match(
    graph: &FkGraph,
    table: &RestoreTable,
    row: &RestoreRow,
    changed: &[String],
    changed_to_null: bool,
) -> String {
    let key = &graph.nodes[table.node].key;
    if !key.is_ctid() {
        return key
            .columns()
            .iter()
            .map(|k| {
                format!(
                    "{} = {}",
                    quote_ident(&k.name),
                    literal(&table.value(row, &k.name))
                )
            })
            .collect::<Vec<_>>()
            .join(" AND ");
    }
    table
        .columns
        .iter()
        .zip(row)
        .filter(|(c, _)| changed_to_null || !changed.contains(&c.name))
        .map(|(c, v)| match v {
            _ if changed.contains(&c.name) => format!("{} IS NULL", quote_ident(&c.name)),
            Some(v) => format!("{}::text = {}", quote_ident(&c.name), quote_literal(v)),
            None => format!("{} IS NULL", quote_ident(&c.name)),
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// `UPDATE` setting `columns` of `row` back to their captured values (the
/// purge set them to `NULL`, or to their default if not `nulled`).
fn restore_update(
    graph: &FkGraph,
    table: &RestoreTable,
    row: &RestoreRow,
    columns: &[String],
    nulled: bool,
) -> String {
    let set = columns
        .iter()
        .map(|c| format!("{} = {}", quote_ident(c), literal(&table.value(row, c))))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "UPDATE {} SET {set} WHERE {};\n",
        graph.nodes[table.node].qualified(),
        row_match(graph, table, row, columns, nulled)
    )
}

/// Columns an `UPDATE` step of the purge writes.
fn step_columns(graph: &FkGraph, plan: &PurgePlan, edge: usize) -> Vec<String> {
    use crate::model::purge::DeleteAction;
    let reason = plan.steps.iter().find_map(|s| match s {
        PurgeStep::Update { edge: e, reason } if *e == edge => Some(*reason),
        _ => None,
    });
    let e = &graph.edges[edge];
    let action = match reason {
        Some(UpdateReason::DbSetDefault) => DeleteAction::SetDefault,
        _ => DeleteAction::SetNull,
    };
    e.columns_to_set(action).to_vec()
}

/// The restore script. `tables` holds the captured rows of every affected
/// table (any order).
pub fn render(
    graph: &FkGraph,
    plan: &PurgePlan,
    root_rows: usize,
    tables: &[RestoreTable],
    header: &RestoreHeader,
) -> String {
    let by_node = |n: usize| tables.iter().find(|t| t.node == n);
    let breaks = cycle_breaks(plan);
    let deleted_total: usize = tables.iter().map(|t| t.deleted.len()).sum();
    let updated_total: usize = tables.iter().map(|t| t.updated.len()).sum();

    let mut s = String::new();
    let root = graph.root();
    let _ = writeln!(
        s,
        "-- Restore script for a cascade delete, generated by PG Workbench"
    );
    if !header.database.is_empty() {
        let _ = writeln!(s, "-- Database: {}", header.database);
    }
    let _ = writeln!(
        s,
        "-- Root table: {} ({root_rows} row(s) selected)",
        root.display()
    );
    if !header.filter.trim().is_empty() {
        let _ = writeln!(s, "-- Filter used for the preview:");
        for line in header.filter.trim().lines() {
            let _ = writeln!(s, "--   {line}");
        }
    }
    if !header.captured.is_empty() {
        let _ = writeln!(s, "-- Rows captured: {}", header.captured);
    }
    let _ = writeln!(
        s,
        "-- Re-inserts {deleted_total} deleted row(s) and restores the foreign keys of \
         {updated_total} updated row(s).\n\
         --\n\
         -- Run it after the purge to undo it. Rows are inserted parents first, in the\n\
         -- reverse of the purge's delete order:"
    );
    for (i, n) in insert_order(plan).into_iter().enumerate() {
        let rows = by_node(n).map_or(0, |t| t.deleted.len());
        let _ = writeln!(
            s,
            "--   {:>2}. {} ({rows} row(s))",
            i + 1,
            graph.nodes[n].display()
        );
    }
    let _ = writeln!(
        s,
        "--\n\
         -- Notes:\n\
         -- * INSERT and UPDATE triggers fire; rows written by the purge's own triggers\n\
         --   (audit tables, ...) are not undone.\n\
         -- * Rows added since the capture with the same keys make an INSERT fail\n\
         --   (unique violation); nothing is restored then, the transaction rolls back.\n\
         -- * Generated columns are computed again; identity values are kept\n\
         --   (OVERRIDING SYSTEM VALUE). Sequences are not changed."
    );
    if tables
        .iter()
        .any(|t| graph.nodes[t.node].key.is_ctid() && !t.updated.is_empty())
    {
        let _ = writeln!(
            s,
            "-- * Some tables have no primary key: their rows are found again by comparing\n\
             --   every column as text, so identical rows are updated together."
        );
    }
    for w in plan
        .warnings
        .iter()
        .filter(|w| w.severity == Severity::Blocker)
    {
        let _ = writeln!(s, "-- * The purge has a blocker: {}", w.title);
    }

    s.push_str(
        "\nBEGIN;\n\
         SET LOCAL DateStyle = 'ISO, YMD';\n\
         SET LOCAL IntervalStyle = 'postgres';\n\
         SET CONSTRAINTS ALL DEFERRED;\n\
         -- To skip triggers and foreign-key checks (superuser only), uncomment:\n\
         -- SET LOCAL session_replication_role = replica;\n",
    );

    let mut section = 0;
    for n in insert_order(plan) {
        let Some(table) = by_node(n) else { continue };
        if table.deleted.is_empty() {
            continue;
        }
        section += 1;
        let node = &graph.nodes[n];
        let nulled: Vec<String> = breaks
            .iter()
            .map(|&e| &graph.edges[e])
            .filter(|e| e.child == n)
            .flat_map(|e| e.child_columns.iter().cloned())
            .collect();
        let self_ref = graph.edges.iter().any(|e| e.child == n && e.parent == n);
        let _ = writeln!(
            s,
            "\n-- {section}. {}: {} row(s)",
            node.display(),
            table.deleted.len()
        );
        if !nulled.is_empty() {
            let _ = writeln!(
                s,
                "-- {} inserted as NULL (foreign-key cycle), set at the end.",
                nulled.join(", ")
            );
        }
        if self_ref {
            let _ = writeln!(
                s,
                "-- Self-referencing: one statement, so rows may reference each other."
            );
        }
        let insert: Vec<usize> = (0..table.columns.len())
            .filter(|&i| !table.columns[i].generated)
            .collect();
        let overriding = if insert.iter().any(|&i| table.columns[i].identity_always) {
            " OVERRIDING SYSTEM VALUE"
        } else {
            ""
        };
        let head = format!(
            "INSERT INTO {} ({}){overriding} VALUES\n",
            node.qualified(),
            insert
                .iter()
                .map(|&i| quote_ident(&table.columns[i].name))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let batch = if self_ref {
            table.deleted.len()
        } else {
            INSERT_BATCH
        };
        for chunk in table.deleted.chunks(batch.max(1)) {
            s.push_str(&head);
            let rows: Vec<String> = chunk
                .iter()
                .map(|row| {
                    let values: Vec<String> = insert
                        .iter()
                        .map(|&i| {
                            if nulled.contains(&table.columns[i].name) {
                                "NULL".into()
                            } else {
                                literal(&row[i])
                            }
                        })
                        .collect();
                    format!("  ({})", values.join(", "))
                })
                .collect();
            s.push_str(&rows.join(",\n"));
            s.push_str(";\n");
        }
    }

    // Cycle-break columns, now that every row exists.
    for &e in &breaks {
        let edge = &graph.edges[e];
        let Some(table) = by_node(edge.child) else {
            continue;
        };
        let rows: Vec<&RestoreRow> = table
            .deleted
            .iter()
            .filter(|row| {
                edge.child_columns
                    .iter()
                    .any(|c| table.value(row, c).is_some())
            })
            .collect();
        if rows.is_empty() {
            continue;
        }
        let _ = writeln!(
            s,
            "\n-- Foreign-key cycle: restore {} of {} ({}): {} row(s)",
            edge.child_columns.join(", "),
            graph.nodes[edge.child].display(),
            edge.name,
            rows.len()
        );
        for row in rows {
            s.push_str(&restore_update(
                graph,
                table,
                row,
                &edge.child_columns,
                true,
            ));
        }
    }

    // Rows the purge kept but detached.
    for step in &plan.steps {
        let PurgeStep::Update { edge, reason } = *step else {
            continue;
        };
        if reason == UpdateReason::CycleBreak {
            continue;
        }
        let e = &graph.edges[edge];
        let Some(table) = by_node(e.child) else {
            continue;
        };
        let rows: Vec<&RestoreRow> = table
            .updated
            .iter()
            .filter(|(u, _)| *u == edge)
            .map(|(_, r)| r)
            .collect();
        if rows.is_empty() {
            continue;
        }
        let columns = step_columns(graph, plan, edge);
        let what = match reason {
            UpdateReason::Detach => "detached in the preview",
            UpdateReason::DbSetNull => "ON DELETE SET NULL",
            UpdateReason::DbSetDefault => "ON DELETE SET DEFAULT",
            UpdateReason::CycleBreak => unreachable!("skipped above"),
        };
        let _ = writeln!(
            s,
            "\n-- Restore {} of {} ({}, {what}): {} row(s)",
            columns.join(", "),
            graph.nodes[e.child].display(),
            e.name,
            rows.len()
        );
        let nulled = reason != UpdateReason::DbSetDefault;
        for row in rows {
            s.push_str(&restore_update(graph, table, row, &columns, nulled));
        }
    }

    if tables.iter().all(|t| t.row_count() == 0) {
        s.push_str("\n-- Nothing to restore: the purge affects no rows.\n");
    }
    s.push_str("\nCOMMIT;\n");
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::purge::{
        EdgeOverride, FkAction, FkEdge, KeyColumn, Overrides, RowKey, TableNode,
    };
    use crate::sql::purge_generator::plan;

    fn node(name: &str, key: Option<&str>) -> TableNode {
        TableNode {
            oid: 0,
            schema: "s".into(),
            name: name.into(),
            key: match key {
                Some(k) => RowKey::Primary(vec![KeyColumn {
                    name: k.into(),
                    sql_type: "bigint".into(),
                }]),
                None => RowKey::Ctid,
            },
            delete_triggers: Vec::new(),
            update_triggers: Vec::new(),
            row_security: false,
            row_estimate: 10,
            depth: 0,
        }
    }

    fn edge(name: &str, child: usize, parent: usize, col: &str, nullable: bool) -> FkEdge {
        FkEdge {
            name: name.into(),
            child,
            parent,
            child_columns: vec![col.into()],
            parent_columns: vec!["id".into()],
            on_delete: FkAction::NoAction,
            set_columns: Vec::new(),
            nullable,
            deferrable: false,
            initially_deferred: false,
            indexed: true,
        }
    }

    fn column(name: &str) -> RestoreColumn {
        RestoreColumn {
            name: name.into(),
            generated: false,
            identity_always: false,
        }
    }

    fn row(values: &[Option<&str>]) -> RestoreRow {
        values.iter().map(|v| v.map(str::to_owned)).collect()
    }

    /// order(0) <- item(1).order_id; item(1) <- note(2).item_id (nullable).
    fn chain() -> FkGraph {
        FkGraph {
            nodes: vec![node("order", Some("id")), node("item", Some("id")), {
                let mut n = node("note", Some("id"));
                n.depth = 2;
                n
            }],
            edges: vec![
                edge("item_order_fk", 1, 0, "order_id", false),
                edge("note_item_fk", 2, 1, "item_id", true),
            ],
        }
    }

    #[test]
    fn parents_are_inserted_first() {
        let graph = chain();
        let plan = plan(&graph, &Overrides::new());
        assert_eq!(insert_order(&plan), vec![0, 1, 2]);
        let tables = vec![
            RestoreTable {
                node: 2,
                columns: vec![column("id"), column("item_id"), column("body")],
                deleted: vec![row(&[Some("7"), Some("3"), Some("it's \\ fine")])],
                updated: Vec::new(),
            },
            RestoreTable {
                node: 0,
                columns: vec![column("id")],
                deleted: vec![row(&[Some("1")])],
                updated: Vec::new(),
            },
            RestoreTable {
                node: 1,
                columns: vec![column("id"), column("order_id"), column("note")],
                deleted: vec![row(&[Some("3"), Some("1"), None])],
                updated: Vec::new(),
            },
        ];
        let sql = render(&graph, &plan, 1, &tables, &RestoreHeader::default());
        let order = sql.find("INSERT INTO s.\"order\"").unwrap();
        let item = sql.find("INSERT INTO s.item").unwrap();
        let note = sql.find("INSERT INTO s.note").unwrap();
        assert!(order < item && item < note, "{sql}");
        assert!(sql.contains("('3', '1', NULL)"), "{sql}");
        assert!(sql.contains(r"('7', '3', E'it''s \\ fine')"), "{sql}");
        assert!(sql.trim_start().starts_with("--"));
        assert!(sql.contains("\nBEGIN;\n") && sql.trim_end().ends_with("COMMIT;"));
    }

    #[test]
    fn detached_rows_get_their_foreign_key_back() {
        let graph = chain();
        let mut overrides = Overrides::new();
        overrides.insert(graph.edges[1].key(&graph), EdgeOverride::SetNull);
        let plan = plan(&graph, &overrides);
        assert!(!plan.deleted[2]);
        let mut note = RestoreTable {
            node: 2,
            columns: vec![column("id"), column("item_id")],
            ..Default::default()
        };
        note.push_row("u1", row(&[Some("7"), Some("3")])).unwrap();
        assert!(note.push_row("x1", Vec::new()).is_err());
        let tables = vec![
            RestoreTable {
                node: 0,
                columns: vec![column("id")],
                deleted: vec![row(&[Some("1")])],
                updated: Vec::new(),
            },
            RestoreTable {
                node: 1,
                columns: vec![column("id"), column("order_id")],
                deleted: vec![row(&[Some("3"), Some("1")])],
                updated: Vec::new(),
            },
            note,
        ];
        let sql = render(&graph, &plan, 1, &tables, &RestoreHeader::default());
        assert!(!sql.contains("INSERT INTO s.note"), "{sql}");
        let update = sql
            .find("UPDATE s.note SET item_id = '3' WHERE id = '7';")
            .unwrap();
        assert!(update > sql.find("INSERT INTO s.item").unwrap(), "{sql}");
    }

    #[test]
    fn generated_identity_and_batches() {
        let graph = FkGraph {
            nodes: vec![node("t", Some("id"))],
            edges: Vec::new(),
        };
        let plan = plan(&graph, &Overrides::new());
        let table = RestoreTable {
            node: 0,
            columns: vec![
                RestoreColumn {
                    name: "id".into(),
                    generated: false,
                    identity_always: true,
                },
                RestoreColumn {
                    name: "total".into(),
                    generated: true,
                    identity_always: false,
                },
            ],
            deleted: (0..INSERT_BATCH + 1)
                .map(|i| row(&[Some(&i.to_string()), Some("9")]))
                .collect(),
            updated: Vec::new(),
        };
        let sql = render(&graph, &plan, 1, &[table], &RestoreHeader::default());
        assert_eq!(
            sql.matches("INSERT INTO s.t (id) OVERRIDING SYSTEM VALUE VALUES")
                .count(),
            2,
            "{sql}"
        );
        assert!(!sql.contains("total"), "{sql}");
    }

    #[test]
    fn self_reference_is_one_statement() {
        let graph = FkGraph {
            nodes: vec![node("tree", Some("id"))],
            edges: vec![edge("tree_parent_fk", 0, 0, "parent_id", true)],
        };
        let plan = plan(&graph, &Overrides::new());
        let table = RestoreTable {
            node: 0,
            columns: vec![column("id"), column("parent_id")],
            deleted: (0..INSERT_BATCH * 2)
                .map(|i| row(&[Some(&i.to_string()), Some("0")]))
                .collect(),
            updated: Vec::new(),
        };
        let sql = render(&graph, &plan, 1, &[table], &RestoreHeader::default());
        assert_eq!(sql.matches("INSERT INTO").count(), 1, "{sql}");
    }

    #[test]
    fn cycle_break_columns_are_set_after_inserting() {
        // a(0) <- b(1).a_id ; b(1) <- a(0).b_id (nullable): a cycle.
        let mut graph = FkGraph {
            nodes: vec![node("a", Some("id")), node("b", Some("id"))],
            edges: vec![
                edge("b_a_fk", 1, 0, "a_id", false),
                edge("a_b_fk", 0, 1, "b_id", true),
            ],
        };
        graph.nodes[1].depth = 1;
        let plan = plan(&graph, &Overrides::new());
        let breaks = cycle_breaks(&plan);
        assert_eq!(breaks, vec![1], "{:?}", plan.steps);
        let tables = vec![
            RestoreTable {
                node: 0,
                columns: vec![column("id"), column("b_id")],
                deleted: vec![row(&[Some("1"), Some("2")])],
                updated: Vec::new(),
            },
            RestoreTable {
                node: 1,
                columns: vec![column("id"), column("a_id")],
                deleted: vec![row(&[Some("2"), Some("1")])],
                updated: Vec::new(),
            },
        ];
        let sql = render(&graph, &plan, 1, &tables, &RestoreHeader::default());
        assert!(
            sql.contains("INSERT INTO s.a (id, b_id) VALUES\n  ('1', NULL);"),
            "{sql}"
        );
        let fix = sql
            .find("UPDATE s.a SET b_id = '2' WHERE id = '1';")
            .unwrap();
        assert!(fix > sql.find("INSERT INTO s.b").unwrap(), "{sql}");
    }

    #[test]
    fn keyless_tables_match_every_other_column() {
        let mut graph = chain();
        graph.nodes[2].key = RowKey::Ctid;
        let mut overrides = Overrides::new();
        overrides.insert(graph.edges[1].key(&graph), EdgeOverride::SetNull);
        let plan = plan(&graph, &overrides);
        let note = RestoreTable {
            node: 2,
            columns: vec![column("body"), column("item_id"), column("extra")],
            deleted: Vec::new(),
            updated: vec![(1, row(&[Some("x"), Some("3"), None]))],
        };
        let sql = render(&graph, &plan, 1, &[note], &RestoreHeader::default());
        assert!(
            sql.contains(
                "UPDATE s.note SET item_id = '3' WHERE body::text = 'x' AND item_id IS NULL \
                 AND extra IS NULL;"
            ),
            "{sql}"
        );
    }
}
