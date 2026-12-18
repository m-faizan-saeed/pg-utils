//! Cascade delete on the database: foreign-key graph introspection, the
//! read-only impact scan, paged row previews, backups, dry runs and the
//! real purge. Every operation runs on a pooled session (see
//! [`super::DbCommand::Purge`]) so it can be cancelled on its own.
//!
//! Preview work never changes data. PostgreSQL refuses `CREATE TEMP TABLE`
//! in a read-only transaction but allows writing to temporary tables, so a
//! preview transaction creates its staging tables first, then switches to
//! `READ ONLY` before any user-written SQL (the filter) or staging query
//! runs, and always ends in `ROLLBACK`.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio_postgres::{Client, IsolationLevel, Transaction};

use super::format_pg_error;
use crate::model::purge::{
    DryRunResult, FkAction, FkEdge, FkGraph, Impact, KeyColumn, Overrides, PurgePlan, PurgeStep,
    RootKey, RowKey, StatementOutcome, TableNode, UpdateReason,
};
use crate::query::decode::Session;
use crate::query::executor::query_decoded;
use crate::query::{QueryOutput, export};
use crate::sql::purge_generator::{
    self as generator, PurgeScript, ScriptStatement, Seed, StatementKind,
};
use crate::sql::purge_restore::{self, RestoreColumn, RestoreHeader, RestoreTable};

/// Refuse graphs larger than this (usually a sign of a hub table such as
/// `users` with references from everywhere).
pub const MAX_GRAPH_TABLES: usize = 400;

/// A purge operation requested by a cascade-delete tab.
#[derive(Debug)]
pub struct PurgeRequest {
    pub tab: u64,
    /// Unique per run; used for cancellation.
    pub request: u64,
    pub op: PurgeOp,
}

/// The graph, the user's choices and the selected root rows.
#[derive(Debug, Clone)]
pub struct Selection {
    pub graph: Arc<FkGraph>,
    pub overrides: Overrides,
    pub keys: Arc<Vec<RootKey>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupFormat {
    /// One JSON document with every table.
    Json,
    /// One CSV file per table.
    Csv,
    /// A restore script: `INSERT`s in insert order, then the `UPDATE`s that
    /// put detached foreign keys back.
    Sql,
}

#[derive(Debug)]
pub enum PurgeOp {
    /// Introspect, select the root rows with the filter and count the
    /// impact (read only).
    Scan {
        schema: String,
        table: String,
        /// `WHERE` condition; empty scans the whole table.
        filter: String,
        limit: usize,
        overrides: Overrides,
    },
    /// Count the impact again for a new selection / overrides (read only).
    Impact(Selection),
    /// One page of a table's affected rows (read only). `root_rows`: the
    /// scanned root rows (`keys` = all of them) for row selection.
    Rows {
        selection: Selection,
        node: usize,
        root_rows: bool,
        offset: usize,
        /// `None`: every row (exports).
        limit: Option<usize>,
    },
    /// Every affected row of every table (read only).
    Backup {
        selection: Selection,
        format: BackupFormat,
        /// For the restore script's header.
        header: RestoreHeader,
    },
    /// Run the script: a dry run (`commit: false`, always rolled back) or
    /// the real purge.
    Run {
        graph: Arc<FkGraph>,
        plan: Arc<PurgePlan>,
        script: Arc<PurgeScript>,
        commit: bool,
    },
}

impl PurgeOp {
    /// Nothing is changed, so running it again on a new session is safe.
    pub fn is_repeatable(&self) -> bool {
        !matches!(self, Self::Run { commit: true, .. })
    }
}

#[derive(Debug)]
pub struct ScanResult {
    pub graph: Arc<FkGraph>,
    /// Root rows matching the filter, in key order (at most `limit`).
    pub keys: Vec<RootKey>,
    /// More rows matched than `limit`.
    pub truncated: bool,
    pub impact: Impact,
}

/// Rows of one table, without the key helper columns: the first column is
/// the action (`delete`, `set null: <fk>`, ...), then the table's columns.
#[derive(Debug)]
pub struct RowsPage {
    pub node: usize,
    pub root_rows: bool,
    pub offset: usize,
    pub output: QueryOutput,
    /// Key of each row (same order as `output.rows`).
    pub keys: Vec<RootKey>,
}

#[derive(Debug)]
pub enum BackupData {
    Json(String),
    /// (file name, contents)
    Csv(Vec<(String, String)>),
    /// Restore script.
    Sql(String),
}

#[derive(Debug)]
pub enum PurgeResponse {
    Scanned(Box<ScanResult>),
    Impact(Impact),
    Rows(Box<RowsPage>),
    Backup(BackupData),
    Ran(DryRunResult),
}

/// Run `op` on `client` (not inside a transaction).
pub async fn run(client: &mut Client, op: &PurgeOp) -> Result<PurgeResponse, String> {
    match op {
        PurgeOp::Scan {
            schema,
            table,
            filter,
            limit,
            overrides,
        } => scan(client, schema, table, filter, *limit, overrides)
            .await
            .map(|r| PurgeResponse::Scanned(Box::new(r))),
        PurgeOp::Impact(selection) => impact(client, selection).await.map(PurgeResponse::Impact),
        PurgeOp::Rows {
            selection,
            node,
            root_rows,
            offset,
            limit,
        } => rows(client, selection, *node, *root_rows, *offset, *limit)
            .await
            .map(|r| PurgeResponse::Rows(Box::new(r))),
        PurgeOp::Backup {
            selection,
            format: BackupFormat::Sql,
            header,
        } => restore_script(client, selection, header)
            .await
            .map(|sql| PurgeResponse::Backup(BackupData::Sql(sql))),
        PurgeOp::Backup {
            selection, format, ..
        } => backup(client, selection, *format)
            .await
            .map(PurgeResponse::Backup),
        PurgeOp::Run {
            graph,
            plan,
            script,
            commit,
        } => Ok(PurgeResponse::Ran(
            run_script(client, graph, plan, script, *commit).await,
        )),
    }
}

fn pg(e: tokio_postgres::Error) -> String {
    format_pg_error(&e, None)
}

// ---- graph introspection -----------------------------------------------------------

/// Incoming foreign keys of a set of tables.
const EDGES_SQL: &str = r#"
SELECT c.conname::text,
       c.conrelid,
       c.confrelid,
       c.confdeltype::text,
       c.condeferrable,
       c.condeferred,
       ARRAY(SELECT a.attname::text
             FROM unnest(c.conkey) WITH ORDINALITY AS k(attnum, ord)
             JOIN pg_catalog.pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.attnum
             ORDER BY k.ord) AS child_columns,
       ARRAY(SELECT a.attname::text
             FROM unnest(c.confkey) WITH ORDINALITY AS k(attnum, ord)
             JOIN pg_catalog.pg_attribute a ON a.attrelid = c.confrelid AND a.attnum = k.attnum
             ORDER BY k.ord) AS parent_columns,
       NOT EXISTS (SELECT 1
                   FROM unnest(c.conkey) AS k(attnum)
                   JOIN pg_catalog.pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.attnum
                   WHERE a.attnotnull) AS nullable,
       EXISTS (SELECT 1
               FROM pg_catalog.pg_index i
               WHERE i.indrelid = c.conrelid
                 AND i.indisvalid
                 AND i.indpred IS NULL
                 AND i.indnkeyatts >= cardinality(c.conkey)
                 AND (string_to_array(i.indkey::text, ' ')::int2[])[1:cardinality(c.conkey)] @> c.conkey
                 AND (string_to_array(i.indkey::text, ' ')::int2[])[1:cardinality(c.conkey)] <@ c.conkey
              ) AS indexed,
       -- confdelsetcols exists from PostgreSQL 15; read it through jsonb so
       -- the query also works on 14 (absent key = all columns).
       ARRAY(SELECT a.attname::text
             FROM jsonb_array_elements_text(
                      COALESCE(NULLIF(to_jsonb(c) -> 'confdelsetcols', 'null'::jsonb), '[]'::jsonb)
                  ) WITH ORDINALITY AS k(attnum, ord)
             JOIN pg_catalog.pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.attnum::int2
             ORDER BY k.ord) AS set_columns
FROM pg_catalog.pg_constraint c
WHERE c.contype = 'f'
  AND c.confrelid = ANY($1::oid[])
  AND c.conparentid = 0
ORDER BY c.confrelid, c.conrelid, c.conname
"#;

const TABLES_SQL: &str = r#"
SELECT c.oid, n.nspname::text, c.relname::text, c.reltuples::int8, c.relrowsecurity
FROM pg_catalog.pg_class c
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
WHERE c.oid = ANY($1::oid[])
"#;

/// Unique, valid, non-partial indexes on plain columns; the primary key
/// first. `format_type` runs with an empty `search_path`, so every type is
/// schema-qualified.
const KEYS_SQL: &str = r#"
SELECT i.indrelid,
       ic.relname::text,
       i.indisprimary,
       i.indnkeyatts::int4,
       ARRAY(SELECT a.attname::text
             FROM unnest(string_to_array(i.indkey::text, ' ')::int2[]) WITH ORDINALITY AS k(attnum, ord)
             JOIN pg_catalog.pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.attnum
             WHERE k.ord <= i.indnkeyatts
             ORDER BY k.ord) AS names,
       ARRAY(SELECT pg_catalog.format_type(a.atttypid, a.atttypmod)
                    || CASE WHEN a.attcollation <> 0 AND a.attcollation <> t.typcollation
                            THEN ' COLLATE ' || quote_ident(cn.nspname) || '.' || quote_ident(co.collname)
                            ELSE '' END
             FROM unnest(string_to_array(i.indkey::text, ' ')::int2[]) WITH ORDINALITY AS k(attnum, ord)
             JOIN pg_catalog.pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.attnum
             JOIN pg_catalog.pg_type t ON t.oid = a.atttypid
             LEFT JOIN pg_catalog.pg_collation co ON co.oid = a.attcollation
             LEFT JOIN pg_catalog.pg_namespace cn ON cn.oid = co.collnamespace
             WHERE k.ord <= i.indnkeyatts
             ORDER BY k.ord) AS types,
       NOT EXISTS (SELECT 1
                   FROM unnest(string_to_array(i.indkey::text, ' ')::int2[]) WITH ORDINALITY AS k(attnum, ord)
                   JOIN pg_catalog.pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.attnum
                   WHERE k.ord <= i.indnkeyatts AND NOT a.attnotnull) AS not_null
FROM pg_catalog.pg_index i
JOIN pg_catalog.pg_class ic ON ic.oid = i.indexrelid
WHERE i.indrelid = ANY($1::oid[])
  AND i.indisunique
  AND i.indisvalid
  AND i.indpred IS NULL
  AND i.indexprs IS NULL
ORDER BY i.indrelid, i.indisprimary DESC, i.indnkeyatts, ic.relname
"#;

/// Enabled user triggers; `tgtype` bit 3 = DELETE, bit 4 = UPDATE.
const TRIGGERS_SQL: &str = r#"
SELECT t.tgrelid, t.tgname::text, t.tgtype::int4
FROM pg_catalog.pg_trigger t
WHERE t.tgrelid = ANY($1::oid[])
  AND NOT t.tgisinternal
  AND t.tgenabled <> 'D'
ORDER BY t.tgrelid, t.tgname
"#;

/// Build the incoming foreign-key graph of `schema.table`, level by level.
pub async fn load_graph(
    tx: &Transaction<'_>,
    schema: &str,
    table: &str,
) -> Result<FkGraph, String> {
    let root: u32 = tx
        .query_opt(
            "SELECT c.oid FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind IN ('r', 'p')",
            &[&schema, &table],
        )
        .await
        .map_err(pg)?
        .ok_or_else(|| format!("table {schema}.{table} not found"))?
        .get(0);

    let mut graph = FkGraph::default();
    let mut index: HashMap<u32, usize> = HashMap::new();
    load_nodes(tx, &[root], 0, &mut graph, &mut index).await?;
    let mut frontier = vec![root];
    let mut depth = 0;
    while !frontier.is_empty() {
        depth += 1;
        let rows = tx.query(EDGES_SQL, &[&frontier]).await.map_err(pg)?;
        let mut new: Vec<u32> = Vec::new();
        for r in &rows {
            let child: u32 = r.get(1);
            if !index.contains_key(&child) && !new.contains(&child) {
                new.push(child);
            }
        }
        if graph.nodes.len() + new.len() > MAX_GRAPH_TABLES {
            return Err(format!(
                "the dependency graph of {schema}.{table} has more than {MAX_GRAPH_TABLES} \
                 tables; pick a table further down the hierarchy"
            ));
        }
        load_nodes(tx, &new, depth, &mut graph, &mut index).await?;
        for r in &rows {
            let code: String = r.get(3);
            graph.edges.push(FkEdge {
                name: r.get(0),
                child: index[&r.get::<_, u32>(1)],
                parent: index[&r.get::<_, u32>(2)],
                on_delete: FkAction::from_code(code.chars().next().unwrap_or('a')),
                deferrable: r.get(4),
                initially_deferred: r.get(5),
                child_columns: r.get(6),
                parent_columns: r.get(7),
                nullable: r.get(8),
                indexed: r.get(9),
                set_columns: r.get(10),
            });
        }
        frontier = new;
    }
    graph
        .edges
        .sort_by(|a, b| (a.parent, a.child, &a.name).cmp(&(b.parent, b.child, &b.name)));
    Ok(graph)
}

/// Add the tables `oids` (sorted by name) to the graph.
async fn load_nodes(
    tx: &Transaction<'_>,
    oids: &[u32],
    depth: usize,
    graph: &mut FkGraph,
    index: &mut HashMap<u32, usize>,
) -> Result<(), String> {
    if oids.is_empty() {
        return Ok(());
    }
    let oids = oids.to_vec();
    let mut tables: Vec<TableNode> = tx
        .query(TABLES_SQL, &[&oids])
        .await
        .map_err(pg)?
        .iter()
        .map(|r| TableNode {
            oid: r.get(0),
            schema: r.get(1),
            name: r.get(2),
            row_estimate: r.get(3),
            row_security: r.get(4),
            key: RowKey::Ctid,
            delete_triggers: Vec::new(),
            update_triggers: Vec::new(),
            depth,
        })
        .collect();
    tables.sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));

    let mut keys: HashMap<u32, RowKey> = HashMap::new();
    for r in tx.query(KEYS_SQL, &[&oids]).await.map_err(pg)? {
        let rel: u32 = r.get(0);
        let primary: bool = r.get(2);
        let width: i32 = r.get(3);
        let names: Vec<String> = r.get(4);
        let types: Vec<String> = r.get(5);
        let not_null: bool = r.get(6);
        if keys.contains_key(&rel)
            || names.len() != width as usize
            || types.len() != names.len()
            || !(primary || not_null)
        {
            continue;
        }
        let columns = names
            .into_iter()
            .zip(types)
            .map(|(name, sql_type)| KeyColumn { name, sql_type })
            .collect();
        keys.insert(
            rel,
            if primary {
                RowKey::Primary(columns)
            } else {
                RowKey::Unique {
                    index: r.get(1),
                    columns,
                }
            },
        );
    }
    let triggers = tx.query(TRIGGERS_SQL, &[&oids]).await.map_err(pg)?;

    for mut t in tables {
        if let Some(k) = keys.remove(&t.oid) {
            t.key = k;
        }
        for r in triggers.iter().filter(|r| r.get::<_, u32>(0) == t.oid) {
            let name: String = r.get(1);
            let ty: i32 = r.get(2);
            if ty & (1 << 3) != 0 {
                t.delete_triggers.push(name.clone());
            }
            if ty & (1 << 4) != 0 {
                t.update_triggers.push(name);
            }
        }
        index.insert(t.oid, graph.nodes.len());
        graph.nodes.push(t);
    }
    Ok(())
}

// ---- preview transactions ----------------------------------------------------------

/// Run statements, reporting a failure with the statement's comment.
async fn execute_all(tx: &Transaction<'_>, statements: &[ScriptStatement]) -> Result<(), String> {
    for st in statements {
        tx.execute(&st.sql, &[])
            .await
            .map_err(|e| format!("{}:\n{}", st.comment, format_pg_error(&e, Some(&st.sql))))?;
    }
    Ok(())
}

/// Start a preview: repeatable read, staging tables created, then read only.
async fn preview<'c>(
    client: &'c mut Client,
    statements: &[ScriptStatement],
) -> Result<(Transaction<'c>, Session), String> {
    let tx = client
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .start()
        .await
        .map_err(pg)?;
    let (create, _): (Vec<_>, Vec<_>) = statements
        .iter()
        .cloned()
        .partition(|s| s.kind == StatementKind::CreateStaging);
    execute_all(&tx, &create).await?;
    tx.batch_execute("SET TRANSACTION READ ONLY")
        .await
        .map_err(pg)?;
    let zone: String = tx
        .query_one("SELECT current_setting('TimeZone')", &[])
        .await
        .map_err(pg)?
        .get(0);
    Ok((tx, Session::with_time_zone(&zone)))
}

fn filled(statements: &[ScriptStatement]) -> Vec<ScriptStatement> {
    statements
        .iter()
        .filter(|s| s.kind != StatementKind::CreateStaging)
        .cloned()
        .collect()
}

async fn count(tx: &Transaction<'_>, sql: &str) -> Result<u64, String> {
    let n: i64 = tx
        .query_one(sql, &[])
        .await
        .map_err(|e| format_pg_error(&e, Some(sql)))?
        .get(0);
    Ok(n.max(0) as u64)
}

/// Rows staged for deletion per table and rows hit by each update step.
async fn counts(tx: &Transaction<'_>, graph: &FkGraph, plan: &PurgePlan) -> Result<Impact, String> {
    let mut impact = Impact {
        deleted: vec![0; graph.nodes.len()],
        updated: vec![0; plan.steps.len()],
        elapsed: Duration::ZERO,
    };
    for (n, deleted) in plan.deleted.iter().enumerate() {
        if *deleted {
            impact.deleted[n] = count(tx, &generator::staged_count_sql(graph, n)).await?;
        }
    }
    for (i, step) in plan.steps.iter().enumerate() {
        if let PurgeStep::Update { edge, reason } = *step {
            impact.updated[i] =
                count(tx, &generator::update_count_sql(graph, plan, edge, reason)).await?;
        }
    }
    Ok(impact)
}

async fn scan(
    client: &mut Client,
    schema: &str,
    table: &str,
    filter: &str,
    limit: usize,
    overrides: &Overrides,
) -> Result<ScanResult, String> {
    let started = Instant::now();
    let filter = if filter.trim().is_empty() {
        "true"
    } else {
        generator::validate_filter(filter).map_err(|e| format!("Invalid filter: {e}"))?;
        filter
    };
    let limit = limit.clamp(1, generator::MAX_ROOT_ROWS);

    let tx = client
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .start()
        .await
        .map_err(pg)?;
    // Introspect with an empty search_path (fully qualified type names),
    // then restore it for the user's filter.
    let search_path: String = tx
        .query_one("SELECT current_setting('search_path')", &[])
        .await
        .map_err(pg)?
        .get(0);
    tx.execute("SELECT pg_catalog.set_config('search_path', '', true)", &[])
        .await
        .map_err(pg)?;
    let graph = Arc::new(load_graph(&tx, schema, table).await?);
    tx.execute(
        "SELECT pg_catalog.set_config('search_path', $1, true)",
        &[&search_path],
    )
    .await
    .map_err(pg)?;

    let plan = generator::plan(&graph, overrides);
    let statements =
        generator::staging_statements(&graph, &plan, Seed::Filter { filter, limit }, None);
    let (create, rest): (Vec<_>, Vec<_>) = statements
        .into_iter()
        .partition(|s| s.kind == StatementKind::CreateStaging);
    execute_all(&tx, &create).await?;
    // From here on nothing outside pg_temp can be written.
    tx.batch_execute("SET TRANSACTION READ ONLY")
        .await
        .map_err(pg)?;
    let (seed, stages): (Vec<_>, Vec<_>) = rest
        .into_iter()
        .partition(|s| s.kind == StatementKind::Seed);
    execute_all(&tx, &seed).await?;

    let mut keys: Vec<RootKey> = tx
        .query(&generator::root_keys_sql(&graph), &[])
        .await
        .map_err(pg)?
        .iter()
        .map(|r| {
            (0..r.len())
                .map(|i| r.get::<_, Option<String>>(i).unwrap_or_default())
                .collect()
        })
        .collect();
    let truncated = keys.len() > limit;
    if truncated {
        tx.execute(&generator::trim_root_sql(&graph), &[])
            .await
            .map_err(pg)?;
        keys.truncate(limit);
    }
    execute_all(&tx, &stages).await?;
    let mut impact = counts(&tx, &graph, &plan).await?;
    tx.rollback().await.map_err(pg)?;
    impact.elapsed = started.elapsed();
    Ok(ScanResult {
        graph,
        keys,
        truncated,
        impact,
    })
}

async fn impact(client: &mut Client, selection: &Selection) -> Result<Impact, String> {
    let started = Instant::now();
    let graph = &selection.graph;
    let plan = generator::plan(graph, &selection.overrides);
    let statements = generator::staging_statements(graph, &plan, Seed::Keys(&selection.keys), None);
    let (tx, _) = preview(client, &statements).await?;
    execute_all(&tx, &filled(&statements)).await?;
    let mut impact = counts(&tx, graph, &plan).await?;
    tx.rollback().await.map_err(pg)?;
    impact.elapsed = started.elapsed();
    Ok(impact)
}

/// Split a rows query result: action, key text, sort key, table columns.
fn split_rows(mut output: QueryOutput, key_width: usize) -> (QueryOutput, Vec<RootKey>) {
    let helpers = 1 + 2 * key_width;
    let keys = output
        .rows
        .iter()
        .map(|r| {
            r[1..=key_width]
                .iter()
                .map(|c| c.text.clone().unwrap_or_default())
                .collect()
        })
        .collect();
    output.columns.drain(1..helpers);
    for row in &mut output.rows {
        row.drain(1..helpers);
    }
    output.columns[0].name = "purge action".into();
    (output, keys)
}

async fn rows(
    client: &mut Client,
    selection: &Selection,
    node: usize,
    root_rows: bool,
    offset: usize,
    limit: Option<usize>,
) -> Result<RowsPage, String> {
    let graph = &selection.graph;
    if node >= graph.nodes.len() {
        return Err("unknown table".into());
    }
    let plan = generator::plan(graph, &selection.overrides);
    let only = if root_rows {
        BTreeSet::from([FkGraph::ROOT])
    } else {
        generator::stage_closure(graph, &plan, node)
    };
    let mut statements =
        generator::staging_statements(graph, &plan, Seed::Keys(&selection.keys), Some(&only));
    if root_rows {
        // The scanned rows themselves, without following self-references.
        statements.retain(|s| s.kind != StatementKind::Stage);
    }
    let (tx, session) = preview(client, &statements).await?;
    execute_all(&tx, &filled(&statements)).await?;
    let sql = generator::rows_sql(graph, &plan, node, root_rows, limit.map(|l| (offset, l)));
    let output = query_decoded(&tx, &sql, &session)
        .await
        .map_err(|e| format_pg_error(&e, Some(&sql)))?;
    tx.rollback().await.map_err(pg)?;
    let key_width = graph.nodes[node].key.live_names().len();
    let (output, keys) = split_rows(output, key_width);
    Ok(RowsPage {
        node,
        root_rows,
        offset,
        output,
        keys,
    })
}

/// File-name friendly `schema.table`.
fn file_stem(node: &TableNode) -> String {
    format!("{}.{}", node.schema, node.name)
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

async fn backup(
    client: &mut Client,
    selection: &Selection,
    format: BackupFormat,
) -> Result<BackupData, String> {
    let graph = &selection.graph;
    let plan = generator::plan(graph, &selection.overrides);
    let statements = generator::staging_statements(graph, &plan, Seed::Keys(&selection.keys), None);
    let (tx, session) = preview(client, &statements).await?;
    execute_all(&tx, &filled(&statements)).await?;

    let touched = |n: usize| {
        plan.deleted[n]
            || plan.steps.iter().any(|s| {
                matches!(s, PurgeStep::Update { edge, reason } if graph.edges[*edge].child == n
                    && *reason != UpdateReason::CycleBreak)
            })
    };
    let mut tables = Vec::new();
    for (n, node) in graph.nodes.iter().enumerate() {
        if !touched(n) {
            continue;
        }
        let sql = generator::rows_sql(graph, &plan, n, false, None);
        let output = query_decoded(&tx, &sql, &session)
            .await
            .map_err(|e| format_pg_error(&e, Some(&sql)))?;
        let (output, _) = split_rows(output, node.key.live_names().len());
        if !output.rows.is_empty() {
            tables.push((n, output));
        }
    }
    tx.rollback().await.map_err(pg)?;

    Ok(match format {
        BackupFormat::Json => {
            let mut list = Vec::new();
            for (n, output) in &tables {
                let node = &graph.nodes[*n];
                let rows: serde_json::Value = serde_json::from_str(&export::to_json(
                    &output.columns,
                    output.rows.iter().map(Vec::as_slice),
                ))
                .map_err(|e| e.to_string())?;
                list.push(serde_json::json!({
                    "table": node.display(),
                    "key": node.key.describe(),
                    "rows": rows,
                }));
            }
            let doc = serde_json::json!({
                "generator": "PG Workbench cascade delete backup",
                "root": graph.root().display(),
                "root_rows": selection.keys.len(),
                "tables": list,
            });
            BackupData::Json(serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?)
        }
        BackupFormat::Sql => unreachable!("handled by restore_script"),
        BackupFormat::Csv => BackupData::Csv(
            tables
                .iter()
                .enumerate()
                .map(|(i, (n, output))| {
                    (
                        format!("{:02}_{}.csv", i + 1, file_stem(&graph.nodes[*n])),
                        export::to_csv(&output.columns, output.rows.iter().map(Vec::as_slice)),
                    )
                })
                .collect(),
        ),
    })
}

/// The restore script for the selection: every affected row captured as
/// text in a read-only preview transaction, rendered as `INSERT`s and
/// `UPDATE`s (see [`purge_restore`]).
async fn restore_script(
    client: &mut Client,
    selection: &Selection,
    header: &RestoreHeader,
) -> Result<String, String> {
    let graph = &selection.graph;
    let plan = generator::plan(graph, &selection.overrides);
    let statements = generator::staging_statements(graph, &plan, Seed::Keys(&selection.keys), None);
    let (tx, _) = preview(client, &statements).await?;
    execute_all(&tx, &filled(&statements)).await?;
    tx.batch_execute(purge_restore::CAPTURE_SETTINGS)
        .await
        .map_err(pg)?;

    let touched = |n: usize| {
        plan.deleted[n]
            || plan.steps.iter().any(|s| {
                matches!(s, PurgeStep::Update { edge, reason } if graph.edges[*edge].child == n
                    && *reason != UpdateReason::CycleBreak)
            })
    };
    let mut tables = Vec::new();
    for (n, node) in graph.nodes.iter().enumerate() {
        if !touched(n) {
            continue;
        }
        let sql = purge_restore::columns_sql(node.oid);
        let columns: Vec<RestoreColumn> = tx
            .query(&sql, &[])
            .await
            .map_err(|e| format_pg_error(&e, Some(&sql)))?
            .iter()
            .map(|r| RestoreColumn {
                name: r.get(0),
                identity_always: r.get::<_, String>(1) == "a",
                generated: !r.get::<_, String>(2).is_empty(),
            })
            .collect();
        let names: Vec<String> = columns.iter().map(|c| c.name.clone()).collect();
        let sql = generator::restore_rows_sql(graph, &plan, n, &names);
        let rows = tx
            .query(&sql, &[])
            .await
            .map_err(|e| format_pg_error(&e, Some(&sql)))?;
        let mut table = RestoreTable {
            node: n,
            columns,
            ..Default::default()
        };
        for r in &rows {
            let tag: String = r.get(0);
            let values = (1..r.len())
                .map(|i| r.get::<_, Option<String>>(i))
                .collect();
            table.push_row(&tag, values)?;
        }
        tables.push(table);
    }
    tx.rollback().await.map_err(pg)?;
    Ok(purge_restore::render(
        graph,
        &plan,
        selection.keys.len(),
        &tables,
        header,
    ))
}

/// Execute the script statement by statement, recording each row count.
/// A dry run checks deferred constraints, then always rolls back.
async fn run_script(
    client: &mut Client,
    graph: &FkGraph,
    plan: &PurgePlan,
    script: &PurgeScript,
    commit: bool,
) -> DryRunResult {
    let started = Instant::now();
    let mut result = DryRunResult {
        committed: false,
        statements: Vec::new(),
        error: None,
        elapsed: Duration::ZERO,
    };
    let tx = match client.transaction().await {
        Ok(tx) => tx,
        Err(e) => {
            result.error = Some(pg(e));
            return result;
        }
    };
    for (i, st) in script.statements.iter().enumerate() {
        let (label, step) = match st.kind {
            StatementKind::Step(s) => (generator::step_label(graph, plan, s), Some(s)),
            _ => (
                st.comment.lines().next().unwrap_or_default().to_owned(),
                None,
            ),
        };
        match tx.execute(&st.sql, &[]).await {
            Ok(rows) => result
                .statements
                .push(StatementOutcome { label, step, rows }),
            Err(e) => {
                result.error = Some(format!(
                    "Statement {} failed ({label}):\n{}",
                    i + 1,
                    format_pg_error(&e, Some(&st.sql))
                ));
                break;
            }
        }
    }
    if result.error.is_none() {
        if commit {
            match tx.commit().await {
                Ok(()) => result.committed = true,
                Err(e) => result.error = Some(format!("COMMIT failed:\n{}", pg(e))),
            }
        } else {
            // Deferred constraints are only checked at COMMIT; check now.
            if let Err(e) = tx.batch_execute("SET CONSTRAINTS ALL IMMEDIATE").await {
                result.error = Some(format!("Deferred constraint check failed:\n{}", pg(e)));
            }
            let _ = tx.rollback().await;
        }
    } else {
        let _ = tx.rollback().await;
    }
    result.elapsed = started.elapsed();
    result
}
