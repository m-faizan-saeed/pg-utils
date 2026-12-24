//! Key / value remapper on the database: catalog introspection of the key
//! column and everything referencing it, the parent rows with reference
//! counts (read only), the rows matching an optional `WHERE` filter (read
//! only, like the purge scan), and running the remap script (dry run or for
//! real).
//! Every operation runs on a pooled session (see [`super::DbCommand::Remap`]).

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio_postgres::{Client, IsolationLevel, Transaction};

use super::format_pg_error;
use crate::model::purge::{DryRunResult, StatementOutcome};
use crate::model::remap::{
    Identity, KeyCandidate, MAX_REMAP_COLUMNS, MAX_REMAP_ROWS, ParentRow, RefAction, RemapColumn,
    RemapFk, RemapTarget, ValueKind,
};
use crate::sql::ident::{qualified, quote_ident};
use crate::sql::purge_generator::validate_filter;
use crate::sql::remap_generator::RemapScript;

/// Context columns shown next to each key, at most.
const CONTEXT_COLUMNS: usize = 3;
/// Context text is cut to this many characters.
const CONTEXT_CHARS: usize = 120;
/// Column names preferred as context, in order.
const CONTEXT_PREFERRED: &[&str] = &[
    "name",
    "code",
    "label",
    "title",
    "display_name",
    "description",
    "slug",
    "key",
];

/// A remap operation requested by a key-remap tab.
#[derive(Debug)]
pub struct RemapRequest {
    pub tab: u64,
    /// Unique per run; used for cancellation.
    pub request: u64,
    pub op: RemapOp,
}

#[derive(Debug)]
pub enum RemapOp {
    /// The table's remappable columns and, for `column` (or the primary
    /// key by default), everything the editor needs (read only).
    Load {
        schema: String,
        table: String,
        column: Option<String>,
        /// A `WHERE` condition on the table: [`RemapLoad::scope`] lists the
        /// keys of the rows matching it.
        filter: Option<String>,
    },
    /// The key values (as text) of the rows matching `filter` (read only).
    Scope {
        schema: String,
        table: String,
        column: String,
        filter: String,
    },
    /// Run the script: a dry run (`commit: false`, always rolled back) or
    /// the real remap.
    Run {
        script: Arc<RemapScript>,
        commit: bool,
    },
}

impl RemapOp {
    /// Nothing is changed, so running it again on a new session is safe.
    pub fn is_repeatable(&self) -> bool {
        !matches!(self, Self::Run { commit: true, .. })
    }
}

#[derive(Debug)]
pub struct RemapLoad {
    pub candidates: Vec<KeyCandidate>,
    /// `None` when the table has no remappable column.
    pub target: Option<RemapTarget>,
    /// With a filter: the key values of the rows matching it, or why the
    /// filter failed (the rest of the load still succeeds).
    pub scope: Option<Result<Vec<String>, String>>,
}

#[derive(Debug)]
pub enum RemapResponse {
    Loaded(Box<RemapLoad>),
    Scoped(Vec<String>),
    Ran(DryRunResult),
}

pub async fn run(client: &mut Client, op: &RemapOp) -> Result<RemapResponse, String> {
    match op {
        RemapOp::Load {
            schema,
            table,
            column,
            filter,
        } => load(client, schema, table, column.as_deref(), filter.as_deref())
            .await
            .map(|l| RemapResponse::Loaded(Box::new(l))),
        RemapOp::Scope {
            schema,
            table,
            column,
            filter,
        } => {
            let tx = client
                .build_transaction()
                .isolation_level(IsolationLevel::RepeatableRead)
                .read_only(true)
                .start()
                .await
                .map_err(pg)?;
            let keys = scope_keys(&tx, schema, table, column, filter).await?;
            tx.rollback().await.map_err(pg)?;
            Ok(RemapResponse::Scoped(keys))
        }
        RemapOp::Run { script, commit } => Ok(RemapResponse::Ran(
            run_script(client, script, *commit).await,
        )),
    }
}

fn pg(e: tokio_postgres::Error) -> String {
    format_pg_error(&e, None)
}

fn pg_sql(sql: &str) -> impl Fn(tokio_postgres::Error) -> String + '_ {
    move |e| format_pg_error(&e, Some(sql))
}

// ---- introspection ---------------------------------------------------------------------

const TABLE_SQL: &str = r#"
SELECT c.oid
FROM pg_catalog.pg_class c
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind IN ('r', 'p')
"#;

/// Single-column unique indexes (primary key, unique constraints, unique
/// indexes) on plain columns.
const CANDIDATES_SQL: &str = r#"
SELECT a.attname::text,
       COALESCE(con.conname, ic.relname)::text,
       i.indisprimary,
       pg_catalog.format_type(a.atttypid, a.atttypmod),
       bt.typname::text
FROM pg_catalog.pg_index i
JOIN pg_catalog.pg_class ic ON ic.oid = i.indexrelid
JOIN pg_catalog.pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = i.indkey[0]
JOIN pg_catalog.pg_type t ON t.oid = a.atttypid
JOIN pg_catalog.pg_type bt ON bt.oid = CASE WHEN t.typtype = 'd' THEN t.typbasetype ELSE t.oid END
LEFT JOIN pg_catalog.pg_constraint con ON con.conindid = i.indexrelid AND con.contype IN ('p', 'u')
WHERE i.indrelid = $1
  AND i.indisunique
  AND i.indisvalid
  AND i.indnkeyatts = 1
  AND i.indkey[0] > 0
  AND i.indpred IS NULL
  AND i.indexprs IS NULL
ORDER BY i.indisprimary DESC, (con.conname IS NULL), a.attnum, ic.relname
"#;

/// One column: names, types (domains resolved), identity, unique indexes,
/// check constraints (the table's and the domain's), update triggers, RLS.
const COLUMN_SQL: &str = r#"
SELECT n.nspname::text,
       c.relname::text,
       a.attname::text,
       pg_catalog.format_type(a.atttypid, a.atttypmod),
       bt.typname::text,
       pg_catalog.format_type(bt.oid, CASE WHEN t.typtype = 'd' THEN t.typtypmod ELSE a.atttypmod END),
       CASE WHEN bt.typname = 'varchar'
                 AND (CASE WHEN t.typtype = 'd' THEN t.typtypmod ELSE a.atttypmod END) > 4
            THEN (CASE WHEN t.typtype = 'd' THEN t.typtypmod ELSE a.atttypmod END) - 4 END,
       a.attidentity::text,
       a.attnotnull,
       ARRAY(SELECT ic.relname::text
             FROM pg_catalog.pg_index i
             JOIN pg_catalog.pg_class ic ON ic.oid = i.indexrelid
             WHERE i.indrelid = a.attrelid
               AND i.indisunique
               AND a.attnum = ANY (string_to_array(i.indkey::text, ' ')::int2[])
             ORDER BY ic.relname),
       ARRAY(SELECT k.conname::text
             FROM pg_catalog.pg_constraint k
             WHERE (k.contype = 'c' AND k.conrelid = a.attrelid AND a.attnum = ANY (k.conkey))
                OR (k.contype = 'c' AND k.contypid = a.atttypid AND t.typtype = 'd')
             ORDER BY 1),
       ARRAY(SELECT g.tgname::text
             FROM pg_catalog.pg_trigger g
             WHERE g.tgrelid = a.attrelid
               AND NOT g.tgisinternal
               AND g.tgenabled <> 'D'
               AND (g.tgtype & 16) <> 0
             ORDER BY 1),
       c.relrowsecurity
FROM pg_catalog.pg_attribute a
JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
JOIN pg_catalog.pg_type t ON t.oid = a.atttypid
JOIN pg_catalog.pg_type bt ON bt.oid = CASE WHEN t.typtype = 'd' THEN t.typbasetype ELSE t.oid END
WHERE a.attrelid = $1 AND a.attnum = $2 AND NOT a.attisdropped
"#;

/// Foreign keys whose referenced columns include `($1, $2)`.
/// `conparentid = 0` skips per-partition clones.
const FKS_SQL: &str = r#"
SELECT c.oid,
       c.conname::text,
       c.conrelid,
       n.nspname::text,
       cl.relname::text,
       pg_catalog.pg_get_constraintdef(c.oid),
       c.confupdtype::text,
       c.confdeltype::text,
       c.conkey,
       c.confkey,
       ARRAY(SELECT a.attname::text
             FROM unnest(c.conkey) WITH ORDINALITY AS k(attnum, ord)
             JOIN pg_catalog.pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.attnum
             ORDER BY k.ord),
       ARRAY(SELECT a.attname::text
             FROM unnest(c.confkey) WITH ORDINALITY AS k(attnum, ord)
             JOIN pg_catalog.pg_attribute a ON a.attrelid = c.confrelid AND a.attnum = k.attnum
             ORDER BY k.ord)
FROM pg_catalog.pg_constraint c
JOIN pg_catalog.pg_class cl ON cl.oid = c.conrelid
JOIN pg_catalog.pg_namespace n ON n.oid = cl.relnamespace
WHERE c.contype = 'f'
  AND c.confrelid = $1
  AND $2 = ANY (c.confkey)
  AND c.conparentid = 0
ORDER BY n.nspname, cl.relname, c.conname
"#;

const ATTNUM_SQL: &str = r#"
SELECT a.attnum
FROM pg_catalog.pg_attribute a
WHERE a.attrelid = $1 AND a.attname = $2 AND a.attnum > 0 AND NOT a.attisdropped
"#;

/// Other columns of the target table, in column order.
const OTHER_COLUMNS_SQL: &str = r#"
SELECT a.attname::text
FROM pg_catalog.pg_attribute a
WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped AND a.attnum <> $2
ORDER BY a.attnum
"#;

async fn column_info(
    tx: &Transaction<'_>,
    oid: u32,
    attnum: i16,
    depth: usize,
) -> Result<RemapColumn, String> {
    let r = tx
        .query_one(COLUMN_SQL, &[&oid, &attnum])
        .await
        .map_err(pg_sql(COLUMN_SQL))?;
    let base: String = r.get(4);
    let column: String = r.get(2);
    let kind = ValueKind::from_type_name(&base).ok_or_else(|| {
        format!(
            "{}.{}.{} has type {}, which the remapper does not support \
             (smallint, integer, bigint, text, varchar, uuid)",
            r.get::<_, String>(0),
            r.get::<_, String>(1),
            column,
            r.get::<_, String>(3)
        )
    })?;
    Ok(RemapColumn {
        oid,
        schema: r.get(0),
        table: r.get(1),
        column,
        type_sql: r.get(3),
        base_type_sql: r.get(5),
        kind,
        max_len: r
            .get::<_, Option<i32>>(6)
            .and_then(|n| usize::try_from(n).ok()),
        identity: Identity::from_code(&r.get::<_, String>(7)),
        not_null: r.get(8),
        unique: r.get(9),
        checks: r.get(10),
        update_triggers: r.get(11),
        row_security: r.get(12),
        depth,
    })
}

async fn load(
    client: &mut Client,
    schema: &str,
    table: &str,
    column: Option<&str>,
    filter: Option<&str>,
) -> Result<RemapLoad, String> {
    let tx = client
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await
        .map_err(pg)?;
    // Fully qualified names in format_type / pg_get_constraintdef; the
    // session's search_path comes back for the user's filter.
    let search_path: String = tx
        .query_one("SELECT pg_catalog.current_setting('search_path')", &[])
        .await
        .map_err(pg)?
        .get(0);
    tx.batch_execute("SET LOCAL search_path = ''")
        .await
        .map_err(pg)?;
    let oid: u32 = tx
        .query_opt(TABLE_SQL, &[&schema, &table])
        .await
        .map_err(pg)?
        .ok_or_else(|| format!("table {schema}.{table} not found"))?
        .get(0);

    let mut candidates: Vec<KeyCandidate> = Vec::new();
    for r in tx
        .query(CANDIDATES_SQL, &[&oid])
        .await
        .map_err(pg_sql(CANDIDATES_SQL))?
    {
        let name: String = r.get(0);
        if candidates.iter().any(|c| c.column == name) {
            continue;
        }
        let base: String = r.get(4);
        let type_sql: String = r.get(3);
        candidates.push(KeyCandidate {
            column: name,
            constraint: r.get(1),
            primary: r.get(2),
            unsupported: ValueKind::from_type_name(&base)
                .is_none()
                .then(|| format!("type {type_sql} is not supported")),
            type_sql,
        });
    }
    let chosen = column
        .and_then(|c| {
            candidates
                .iter()
                .find(|k| k.column == c && k.unsupported.is_none())
        })
        .or_else(|| candidates.iter().find(|k| k.unsupported.is_none()))
        .map(|k| k.column.clone());
    let Some(chosen) = chosen else {
        tx.rollback().await.map_err(pg)?;
        return Ok(RemapLoad {
            candidates,
            target: None,
            scope: None,
        });
    };
    let attnum: i16 = tx
        .query_one(ATTNUM_SQL, &[&oid, &chosen])
        .await
        .map_err(pg)?
        .get(0);

    // ---- the column and everything referencing it (transitively) ----------
    let mut columns = vec![column_info(&tx, oid, attnum, 0).await?];
    let mut index: HashMap<(u32, i16), usize> = HashMap::from([((oid, attnum), 0)]);
    let mut fks: Vec<RemapFk> = Vec::new();
    let mut fk_index: HashMap<u32, usize> = HashMap::new();
    let mut queue = VecDeque::from([(oid, attnum, 0usize)]);
    while let Some((rel, att, col)) = queue.pop_front() {
        for r in tx
            .query(FKS_SQL, &[&rel, &att])
            .await
            .map_err(pg_sql(FKS_SQL))?
        {
            let con: u32 = r.get(0);
            let child_oid: u32 = r.get(2);
            let conkey: Vec<i16> = r.get(8);
            let confkey: Vec<i16> = r.get(9);
            let fk = match fk_index.get(&con) {
                Some(&i) => i,
                None => {
                    fks.push(RemapFk {
                        name: r.get(1),
                        child_schema: r.get(3),
                        child_table: r.get(4),
                        child_oid,
                        definition: r.get(5),
                        on_update: RefAction::from_code(&r.get::<_, String>(6)),
                        on_delete: RefAction::from_code(&r.get::<_, String>(7)),
                        child_columns: r.get(10),
                        parent_columns: r.get(11),
                        links: Vec::new(),
                    });
                    fk_index.insert(con, fks.len() - 1);
                    fks.len() - 1
                }
            };
            for (k, _) in confkey.iter().enumerate().filter(|(_, a)| **a == att) {
                let Some(&child_att) = conkey.get(k) else {
                    continue;
                };
                let child = match index.get(&(child_oid, child_att)) {
                    Some(&c) => c,
                    None => {
                        if columns.len() >= MAX_REMAP_COLUMNS {
                            return Err(format!(
                                "more than {MAX_REMAP_COLUMNS} columns reference this key"
                            ));
                        }
                        let depth = columns[col].depth + 1;
                        columns.push(column_info(&tx, child_oid, child_att, depth).await?);
                        let c = columns.len() - 1;
                        index.insert((child_oid, child_att), c);
                        queue.push_back((child_oid, child_att, c));
                        c
                    }
                };
                if !fks[fk].links.contains(&(col, child)) {
                    fks[fk].links.push((col, child));
                }
            }
        }
    }

    let target_col = &columns[0];
    let sequence: Option<String> = tx
        .query_one(
            "SELECT pg_catalog.pg_get_serial_sequence($1, $2)",
            &[&qualified(schema, table), &target_col.column],
        )
        .await
        .map_err(pg)?
        .get(0);

    // ---- parent rows with context ------------------------------------------------
    let others: Vec<String> = tx
        .query(OTHER_COLUMNS_SQL, &[&oid, &attnum])
        .await
        .map_err(pg)?
        .iter()
        .map(|r| r.get(0))
        .collect();
    let mut context_names: Vec<String> = CONTEXT_PREFERRED
        .iter()
        .filter_map(|p| others.iter().find(|o| o.eq_ignore_ascii_case(p)).cloned())
        .collect();
    for o in &others {
        if context_names.len() >= CONTEXT_COLUMNS {
            break;
        }
        if !context_names.contains(o) {
            context_names.push(o.clone());
        }
    }
    context_names.truncate(CONTEXT_COLUMNS);
    let key = quote_ident(&target_col.column);
    let mut select = vec![format!("t.{key}::text")];
    select.extend(
        context_names
            .iter()
            .map(|c| format!("left(t.{}::text, {CONTEXT_CHARS})", quote_ident(c))),
    );
    let sql = format!(
        "SELECT {} FROM {} AS t ORDER BY t.{key} NULLS LAST LIMIT {}",
        select.join(", "),
        qualified(schema, table),
        MAX_REMAP_ROWS + 1
    );
    let rows: Vec<ParentRow> = tx
        .query(&sql, &[])
        .await
        .map_err(pg_sql(&sql))?
        .iter()
        .map(|r| ParentRow {
            value: r.get(0),
            context: (1..r.len()).map(|i| r.get(i)).collect(),
        })
        .collect();
    if rows.len() > MAX_REMAP_ROWS {
        return Err(format!(
            "{schema}.{table} has more than {MAX_REMAP_ROWS} rows; the remapper loads every \
             row into the editor and is meant for lookup tables"
        ));
    }

    // ---- reference counts per value ------------------------------------------------
    let mut refs = vec![HashMap::new()];
    for c in columns.iter().skip(1) {
        let col = c.quoted_column();
        let sql = format!(
            "SELECT x.{col}::text, count(*) FROM {} AS x WHERE x.{col} IS NOT NULL GROUP BY 1",
            c.qualified_table()
        );
        let counts: HashMap<String, u64> = tx
            .query(&sql, &[])
            .await
            .map_err(pg_sql(&sql))?
            .iter()
            .map(|r| (r.get(0), r.get::<_, i64>(1).max(0) as u64))
            .collect();
        refs.push(counts);
    }

    // ---- rows matching the filter (last: a failing filter aborts the
    // transaction) ----------------------------------------------------------------
    let scope = match filter.filter(|f| !f.trim().is_empty()) {
        Some(f) => {
            tx.execute(
                "SELECT pg_catalog.set_config('search_path', $1, true)",
                &[&search_path],
            )
            .await
            .map_err(pg)?;
            Some(scope_keys(&tx, schema, table, &target_col.column, f).await)
        }
        None => None,
    };
    tx.rollback().await.map_err(pg)?;

    Ok(RemapLoad {
        candidates,
        target: Some(RemapTarget {
            oid,
            schema: schema.to_owned(),
            table: table.to_owned(),
            columns,
            fks,
            sequence,
            context_names,
            rows,
            refs,
        }),
        scope,
    })
}

/// The key values of the rows matching the user's `WHERE` condition, run
/// inside a read-only transaction (so a function with side effects in the
/// filter fails) and checked like the purge filter (no `;`, balanced
/// parentheses, closed strings and comments). Column names in the filter
/// refer to the table, unqualified or as `table.column`.
async fn scope_keys(
    tx: &Transaction<'_>,
    schema: &str,
    table: &str,
    column: &str,
    filter: &str,
) -> Result<Vec<String>, String> {
    validate_filter(filter).map_err(|e| format!("Invalid filter: {e}"))?;
    let key = quote_ident(column);
    let sql = format!(
        "SELECT {key}::text FROM {} WHERE {key} IS NOT NULL AND (\n{filter}\n)",
        qualified(schema, table)
    );
    Ok(tx
        .query(&sql, &[])
        .await
        .map_err(pg_sql(&sql))?
        .iter()
        .map(|r| r.get(0))
        .collect())
}

// ---- running the script ------------------------------------------------------------------

/// Execute the script statement by statement, recording each row count;
/// a dry run always ends in `ROLLBACK`.
async fn run_script(client: &mut Client, script: &RemapScript, commit: bool) -> DryRunResult {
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
        let label = script.label(i);
        match tx.execute(st.sql.as_str(), &[]).await {
            Ok(rows) => result.statements.push(StatementOutcome {
                label,
                step: Some(i),
                rows,
            }),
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
    let end = if commit && result.error.is_none() {
        tx.commit().await.map(|()| true)
    } else {
        tx.rollback().await.map(|()| false)
    };
    match end {
        Ok(committed) => result.committed = committed,
        Err(e) => {
            result.error.get_or_insert_with(|| pg(e));
        }
    }
    result.elapsed = started.elapsed();
    result
}
