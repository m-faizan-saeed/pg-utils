//! `pg_catalog` introspection.
//!
//! Everything about one table is read inside a single `REPEATABLE READ READ
//! ONLY` transaction (one consistent snapshot) with `search_path` set to the
//! empty string. The latter makes every `pg_get_*def()` / `pg_get_expr()` /
//! `format_type()` result fully schema-qualified, so the generated script
//! behaves the same no matter which `search_path` it is later executed with.

use tokio_postgres::{Client, GenericClient, IsolationLevel, Row};

use super::DbError;
use crate::model::*;

fn ch(s: &str) -> char {
    s.chars().next().unwrap_or(' ')
}

/// Base tables visible to the current user, from `information_schema`.
pub async fn list_tables(client: &Client) -> Result<Vec<TableSummary>, DbError> {
    const SQL: &str = r#"
        SELECT t.table_schema::text, t.table_name::text
        FROM information_schema.tables t
        WHERE t.table_type = 'BASE TABLE'
          AND t.table_schema NOT IN ('pg_catalog', 'information_schema')
          AND t.table_schema NOT LIKE 'pg\_toast%'
          AND t.table_schema NOT LIKE 'pg\_temp\_%'
        ORDER BY 1, 2"#;
    let rows = client.query(SQL, &[]).await?;
    Ok(rows
        .iter()
        .map(|r| TableSummary {
            schema: r.get(0),
            name: r.get(1),
        })
        .collect())
}

/// Read the complete metadata of `schema.name`.
pub async fn load_table(
    client: &mut Client,
    schema: &str,
    name: &str,
) -> Result<TableMetadata, DbError> {
    let tx = client
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await?;
    tx.execute("SELECT pg_catalog.set_config('search_path', '', true)", &[])
        .await?;

    let version: i32 = tx
        .query_one("SELECT current_setting('server_version_num')::int4", &[])
        .await?
        .get(0);

    let mut meta = load_table_row(&tx, schema, name, version).await?;
    let oid = meta.oid;

    meta.columns = load_columns(&tx, oid, version).await?;
    meta.constraints = load_constraints(&tx, oid).await?;
    meta.incoming_foreign_keys = load_incoming_fks(&tx, oid).await?;
    meta.indexes = load_indexes(&tx, oid).await?;
    meta.sequences = load_sequences(&tx, oid).await?;
    meta.triggers = load_triggers(&tx, oid).await?;
    meta.rules = load_rules(&tx, oid).await?;
    meta.policies = load_policies(&tx, oid).await?;
    meta.statistics = load_statistics(&tx, oid).await?;
    meta.publications = load_publications(&tx, oid, version).await?;
    meta.grants = load_grants(&tx, oid).await?;
    meta.column_grants = load_column_grants(&tx, oid).await?;
    meta.dependent_views = load_dependent_views(&tx, oid).await?;

    let mut relations = vec![oid];
    relations.extend(view_oids(&tx, oid).await?);
    meta.unhandled_dependencies = load_unhandled_dependencies(&tx, oid, &relations).await?;

    tx.commit().await?;
    Ok(meta)
}

async fn load_table_row(
    tx: &impl GenericClient,
    schema: &str,
    name: &str,
    version: i32,
) -> Result<TableMetadata, DbError> {
    const SQL: &str = r#"
        SELECT c.oid,
               n.nspname::text,
               c.relname::text,
               pg_catalog.pg_get_userbyid(c.relowner)::text,
               c.relkind::text,
               c.relpersistence::text,
               CASE WHEN am.amname IS NOT NULL AND am.amname <> 'heap' THEN am.amname::text END,
               CASE WHEN c.reltablespace <> 0 THEN
                   (SELECT spcname::text FROM pg_catalog.pg_tablespace WHERE oid = c.reltablespace)
               END,
               COALESCE(c.reloptions, '{}'::text[])
                 || ARRAY(SELECT 'toast.' || o FROM unnest(tc.reloptions) AS o),
               c.relreplident::text,
               c.relrowsecurity,
               c.relforcerowsecurity,
               c.reltuples::float8,
               pg_catalog.pg_total_relation_size(c.oid),
               pg_catalog.obj_description(c.oid, 'pg_class'),
               c.relispartition,
               EXISTS (SELECT 1 FROM pg_catalog.pg_inherits i WHERE i.inhrelid = c.oid),
               EXISTS (SELECT 1 FROM pg_catalog.pg_inherits i WHERE i.inhparent = c.oid),
               c.reloftype <> 0,
               (SELECT count(*) FROM pg_catalog.pg_attribute a
                 WHERE a.attrelid = c.oid AND a.attisdropped)::int4
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        LEFT JOIN pg_catalog.pg_am am ON am.oid = c.relam
        LEFT JOIN pg_catalog.pg_class tc ON tc.oid = c.reltoastrelid
        WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind IN ('r', 'p')"#;

    let row = tx
        .query_opt(SQL, &[&schema, &name])
        .await?
        .ok_or_else(|| DbError::Message(format!("table {schema}.{name} not found")))?;

    let mut meta = TableMetadata::empty(schema, name);
    meta.oid = row.get(0);
    meta.schema = row.get(1);
    meta.name = row.get(2);
    meta.owner = row.get(3);
    meta.server_version_num = version;
    meta.relkind = ch(row.get(4));
    meta.persistence = ch(row.get(5));
    meta.access_method = row.get(6);
    meta.tablespace = row.get(7);
    meta.options = row.get(8);
    meta.replica_identity = ch(row.get(9));
    meta.row_security = row.get(10);
    meta.force_row_security = row.get(11);
    meta.estimated_rows = row.get(12);
    meta.total_bytes = row.get(13);
    meta.comment = row.get(14);
    meta.is_partition = row.get(15);
    meta.has_inheritance_parent = row.get(16);
    meta.has_inheritance_children = row.get(17);
    meta.is_typed_table = row.get(18);
    meta.dropped_column_count = row.get(19);
    Ok(meta)
}

async fn load_columns(
    tx: &impl GenericClient,
    oid: u32,
    version: i32,
) -> Result<Vec<ColumnInfo>, DbError> {
    // `NULLIF(attstattarget::int4, -1)` covers both the pre-17 (-1 = default)
    // and 17+ (NULL = default) representations.
    const SQL: &str = r#"
        SELECT a.attnum,
               a.attname::text,
               pg_catalog.format_type(a.atttypid, a.atttypmod),
               a.attnotnull,
               CASE WHEN a.attgenerated = '' THEN pg_catalog.pg_get_expr(ad.adbin, ad.adrelid) END,
               a.attidentity::text,
               a.attgenerated::text,
               CASE WHEN a.attgenerated <> '' THEN pg_catalog.pg_get_expr(ad.adbin, ad.adrelid) END,
               CASE WHEN a.attcollation <> 0 AND a.attcollation <> t.typcollation THEN
                   pg_catalog.quote_ident(cn.nspname) || '.' || pg_catalog.quote_ident(co.collname)
               END,
               CASE WHEN a.attstorage <> t.typstorage THEN a.attstorage::text END,
               NULLIF(a.attcompression::text, ''),
               NULLIF(a.attstattarget::int4, -1),
               COALESCE(a.attoptions, '{}'::text[]),
               pg_catalog.col_description(a.attrelid, a.attnum),
               t.typlen,
               t.typalign::text,
               (SELECT s.avg_width FROM pg_catalog.pg_stats s
                 WHERE s.schemaname = n.nspname AND s.tablename = c.relname
                   AND s.attname = a.attname AND NOT s.inherited
                 LIMIT 1)
        FROM pg_catalog.pg_attribute a
        JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        JOIN pg_catalog.pg_type t ON t.oid = a.atttypid
        LEFT JOIN pg_catalog.pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum
        LEFT JOIN pg_catalog.pg_collation co ON co.oid = a.attcollation
        LEFT JOIN pg_catalog.pg_namespace cn ON cn.oid = co.collnamespace
        WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped
        ORDER BY a.attnum"#;

    let rows = tx.query(SQL, &[&oid]).await?;
    let mut columns: Vec<ColumnInfo> = rows
        .iter()
        .map(|r| {
            let identity = match r.get::<_, &str>(5) {
                "a" => Some(IdentityKind::Always),
                "d" => Some(IdentityKind::ByDefault),
                _ => None,
            };
            let generated = match (r.get::<_, &str>(6), r.get::<_, Option<String>>(7)) {
                ("s", Some(expression)) => Some(GeneratedColumn {
                    kind: GeneratedKind::Stored,
                    expression,
                }),
                ("v", Some(expression)) => Some(GeneratedColumn {
                    kind: GeneratedKind::Virtual,
                    expression,
                }),
                _ => None,
            };
            ColumnInfo {
                attnum: r.get(0),
                name: r.get(1),
                data_type: r.get(2),
                not_null: r.get(3),
                not_null_constraint: None,
                default_expr: r.get(4),
                identity,
                generated,
                collation: r.get(8),
                storage: r.get::<_, Option<&str>>(9).map(ch),
                compression: r.get::<_, Option<&str>>(10).map(ch),
                statistics_target: r.get(11),
                options: r.get(12),
                comment: r.get(13),
                type_len: r.get(14),
                type_align: ch(r.get(15)),
                avg_width: r.get(16),
            }
        })
        .collect();

    // PostgreSQL 18+: NOT NULL constraints are named catalog entries.
    if version >= 180000 {
        const NN: &str = r#"
            SELECT a.attname::text, c.conname::text, c.convalidated, c.connoinherit
            FROM pg_catalog.pg_constraint c
            JOIN pg_catalog.pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = c.conkey[1]
            WHERE c.conrelid = $1 AND c.contype = 'n'"#;
        for r in tx.query(NN, &[&oid]).await? {
            let column: &str = r.get(0);
            if let Some(col) = columns.iter_mut().find(|c| c.name == column) {
                col.not_null = true;
                col.not_null_constraint = Some(NotNullConstraint {
                    name: r.get(1),
                    validated: r.get(2),
                    no_inherit: r.get(3),
                });
            }
        }
    }
    Ok(columns)
}

async fn load_constraints(
    tx: &impl GenericClient,
    oid: u32,
) -> Result<Vec<ConstraintInfo>, DbError> {
    const SQL: &str = r#"
        SELECT c.conname::text,
               c.contype::text,
               pg_catalog.pg_get_constraintdef(c.oid),
               c.convalidated,
               ARRAY(SELECT a.attname::text
                     FROM unnest(c.conkey) WITH ORDINALITY AS k(attnum, ord)
                     JOIN pg_catalog.pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.attnum
                     ORDER BY k.ord),
               (c.contype = 'f' AND c.confrelid = c.conrelid),
               pg_catalog.obj_description(c.oid, 'pg_constraint'),
               COALESCE(i.indisclustered, false),
               COALESCE(i.indisreplident, false)
        FROM pg_catalog.pg_constraint c
        LEFT JOIN pg_catalog.pg_index i
               ON i.indexrelid = c.conindid AND c.contype IN ('p', 'u', 'x')
        WHERE c.conrelid = $1 AND c.contype IN ('p', 'u', 'x', 'c', 'f')
        ORDER BY CASE c.contype WHEN 'p' THEN 0 WHEN 'u' THEN 1 WHEN 'x' THEN 2
                                WHEN 'c' THEN 3 ELSE 4 END,
                 c.conname"#;
    let rows = tx.query(SQL, &[&oid]).await?;
    Ok(rows
        .iter()
        .filter_map(|r| {
            Some(ConstraintInfo {
                name: r.get(0),
                kind: ConstraintKind::from_contype(ch(r.get(1)))?,
                definition: r.get(2),
                validated: r.get(3),
                columns: r.get(4),
                self_referencing: r.get(5),
                comment: r.get(6),
                index_clustered: r.get(7),
                index_replica_identity: r.get(8),
            })
        })
        .collect())
}

async fn load_incoming_fks(
    tx: &impl GenericClient,
    oid: u32,
) -> Result<Vec<IncomingForeignKey>, DbError> {
    // `conparentid = 0` skips the per-partition clones of an FK declared on a
    // partitioned child table; dropping the parent constraint drops them too.
    const SQL: &str = r#"
        SELECT c.conname::text, n.nspname::text, cl.relname::text,
               pg_catalog.pg_get_constraintdef(c.oid),
               pg_catalog.obj_description(c.oid, 'pg_constraint')
        FROM pg_catalog.pg_constraint c
        JOIN pg_catalog.pg_class cl ON cl.oid = c.conrelid
        JOIN pg_catalog.pg_namespace n ON n.oid = cl.relnamespace
        WHERE c.contype = 'f' AND c.confrelid = $1 AND c.conrelid <> $1 AND c.conparentid = 0
        ORDER BY n.nspname, cl.relname, c.conname"#;
    let rows = tx.query(SQL, &[&oid]).await?;
    Ok(rows
        .iter()
        .map(|r| IncomingForeignKey {
            name: r.get(0),
            table: QualifiedName::new(r.get::<_, String>(1), r.get::<_, String>(2)),
            definition: r.get(3),
            comment: r.get(4),
        })
        .collect())
}

/// Indexes of a relation, excluding those backing PK/UNIQUE/EXCLUDE
/// constraints (recreated with the constraint itself).
async fn load_indexes(tx: &impl GenericClient, oid: u32) -> Result<Vec<IndexInfo>, DbError> {
    const SQL: &str = r#"
        SELECT ic.relname::text,
               pg_catalog.pg_get_indexdef(i.indexrelid),
               CASE WHEN ic.reltablespace <> 0 THEN
                   (SELECT spcname::text FROM pg_catalog.pg_tablespace WHERE oid = ic.reltablespace)
               END,
               i.indisclustered,
               i.indisreplident,
               i.indisvalid,
               pg_catalog.obj_description(i.indexrelid, 'pg_class')
        FROM pg_catalog.pg_index i
        JOIN pg_catalog.pg_class ic ON ic.oid = i.indexrelid
        WHERE i.indrelid = $1
          AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_constraint c
                          WHERE c.conindid = i.indexrelid AND c.conrelid = i.indrelid
                            AND c.contype IN ('p', 'u', 'x'))
        ORDER BY ic.relname"#;
    let rows = tx.query(SQL, &[&oid]).await?;
    Ok(rows
        .iter()
        .map(|r| IndexInfo {
            name: r.get(0),
            definition: r.get(1),
            tablespace: r.get(2),
            is_clustered: r.get(3),
            is_replica_identity: r.get(4),
            is_valid: r.get(5),
            comment: r.get(6),
        })
        .collect())
}

/// Sequences owned by a column: `deptype 'a'` = serial / OWNED BY,
/// `deptype 'i'` = identity. Same set `pg_get_serial_sequence()` resolves.
async fn load_sequences(tx: &impl GenericClient, oid: u32) -> Result<Vec<SequenceInfo>, DbError> {
    const SQL: &str = r#"
        SELECT sn.nspname::text, s.relname::text, a.attname::text, d.deptype::text,
               pg_catalog.format_type(q.seqtypid, NULL),
               q.seqstart, q.seqincrement, q.seqmin, q.seqmax, q.seqcache, q.seqcycle
        FROM pg_catalog.pg_depend d
        JOIN pg_catalog.pg_class s ON s.oid = d.objid AND s.relkind = 'S'
        JOIN pg_catalog.pg_namespace sn ON sn.oid = s.relnamespace
        JOIN pg_catalog.pg_sequence q ON q.seqrelid = s.oid
        JOIN pg_catalog.pg_attribute a ON a.attrelid = d.refobjid AND a.attnum = d.refobjsubid
        WHERE d.classid = 'pg_catalog.pg_class'::pg_catalog.regclass
          AND d.refclassid = 'pg_catalog.pg_class'::pg_catalog.regclass
          AND d.refobjid = $1
          AND d.deptype IN ('a', 'i')
        ORDER BY a.attnum, s.relname"#;
    let rows = tx.query(SQL, &[&oid]).await?;
    Ok(rows
        .iter()
        .map(|r| SequenceInfo {
            schema: r.get(0),
            name: r.get(1),
            column: r.get(2),
            kind: if r.get::<_, &str>(3) == "i" {
                SequenceKind::Identity
            } else {
                SequenceKind::Serial
            },
            data_type: r.get(4),
            start: r.get(5),
            increment: r.get(6),
            min_value: r.get(7),
            max_value: r.get(8),
            cache: r.get(9),
            cycle: r.get(10),
        })
        .collect())
}

async fn load_triggers(tx: &impl GenericClient, oid: u32) -> Result<Vec<TriggerInfo>, DbError> {
    const SQL: &str = r#"
        SELECT t.tgname::text, pg_catalog.pg_get_triggerdef(t.oid), t.tgenabled::text,
               pg_catalog.obj_description(t.oid, 'pg_trigger')
        FROM pg_catalog.pg_trigger t
        WHERE t.tgrelid = $1 AND NOT t.tgisinternal
        ORDER BY t.tgname"#;
    let rows = tx.query(SQL, &[&oid]).await?;
    Ok(rows
        .iter()
        .map(|r| TriggerInfo {
            name: r.get(0),
            definition: r.get(1),
            enabled: ch(r.get(2)),
            comment: r.get(3),
        })
        .collect())
}

async fn load_rules(tx: &impl GenericClient, oid: u32) -> Result<Vec<RuleInfo>, DbError> {
    const SQL: &str = r#"
        SELECT r.rulename::text, pg_catalog.pg_get_ruledef(r.oid), r.ev_enabled::text,
               pg_catalog.obj_description(r.oid, 'pg_rewrite')
        FROM pg_catalog.pg_rewrite r
        WHERE r.ev_class = $1 AND r.rulename <> '_RETURN'
        ORDER BY r.rulename"#;
    let rows = tx.query(SQL, &[&oid]).await?;
    Ok(rows
        .iter()
        .map(|r| RuleInfo {
            name: r.get(0),
            definition: r.get(1),
            enabled: ch(r.get(2)),
            comment: r.get(3),
        })
        .collect())
}

async fn load_policies(tx: &impl GenericClient, oid: u32) -> Result<Vec<PolicyInfo>, DbError> {
    const SQL: &str = r#"
        SELECT p.polname::text, p.polpermissive, p.polcmd::text,
               ARRAY(SELECT CASE WHEN r = 0 THEN NULL
                                 ELSE pg_catalog.pg_get_userbyid(r)::text END
                     FROM unnest(p.polroles) AS r),
               pg_catalog.pg_get_expr(p.polqual, p.polrelid),
               pg_catalog.pg_get_expr(p.polwithcheck, p.polrelid),
               pg_catalog.obj_description(p.oid, 'pg_policy')
        FROM pg_catalog.pg_policy p
        WHERE p.polrelid = $1
        ORDER BY p.polname"#;
    let rows = tx.query(SQL, &[&oid]).await?;
    Ok(rows
        .iter()
        .map(|r| PolicyInfo {
            name: r.get(0),
            permissive: r.get(1),
            command: ch(r.get(2)),
            roles: r.get(3),
            using_expr: r.get(4),
            check_expr: r.get(5),
            comment: r.get(6),
        })
        .collect())
}

async fn load_statistics(
    tx: &impl GenericClient,
    oid: u32,
) -> Result<Vec<StatisticsInfo>, DbError> {
    const SQL: &str = r#"
        SELECT n.nspname::text, s.stxname::text, pg_catalog.pg_get_statisticsobjdef(s.oid),
               NULLIF(s.stxstattarget::int4, -1),
               pg_catalog.obj_description(s.oid, 'pg_statistic_ext')
        FROM pg_catalog.pg_statistic_ext s
        JOIN pg_catalog.pg_namespace n ON n.oid = s.stxnamespace
        WHERE s.stxrelid = $1
        ORDER BY 1, 2"#;
    let rows = tx.query(SQL, &[&oid]).await?;
    Ok(rows
        .iter()
        .map(|r| StatisticsInfo {
            schema: r.get(0),
            name: r.get(1),
            definition: r.get(2),
            statistics_target: r.get(3),
            comment: r.get(4),
        })
        .collect())
}

async fn load_publications(
    tx: &impl GenericClient,
    oid: u32,
    version: i32,
) -> Result<Vec<PublicationMembership>, DbError> {
    // Column lists and row filters exist since PostgreSQL 15.
    let sql = if version >= 150000 {
        r#"
        SELECT p.pubname::text,
               pg_catalog.pg_get_expr(pr.prqual, pr.prrelid),
               ARRAY(SELECT a.attname::text
                     FROM unnest(pr.prattrs::int2[]) WITH ORDINALITY AS k(attnum, ord)
                     JOIN pg_catalog.pg_attribute a ON a.attrelid = pr.prrelid AND a.attnum = k.attnum
                     ORDER BY k.ord)
        FROM pg_catalog.pg_publication_rel pr
        JOIN pg_catalog.pg_publication p ON p.oid = pr.prpubid
        WHERE pr.prrelid = $1
        ORDER BY 1"#
    } else {
        r#"
        SELECT p.pubname::text, NULL::text, '{}'::text[]
        FROM pg_catalog.pg_publication_rel pr
        JOIN pg_catalog.pg_publication p ON p.oid = pr.prpubid
        WHERE pr.prrelid = $1
        ORDER BY 1"#
    };
    let rows = tx.query(sql, &[&oid]).await?;
    Ok(rows
        .iter()
        .map(|r| PublicationMembership {
            publication: r.get(0),
            row_filter: r.get(1),
            columns: r.get(2),
        })
        .collect())
}

fn grant_from_row(r: &Row, offset: usize) -> GrantInfo {
    GrantInfo {
        grantee: r.get(offset),
        privilege: r.get(offset + 1),
        grantable: r.get(offset + 2),
    }
}

/// Relation-level privileges from `relacl` (owner's implicit rights excluded).
async fn load_grants(tx: &impl GenericClient, oid: u32) -> Result<Vec<GrantInfo>, DbError> {
    const SQL: &str = r#"
        SELECT CASE WHEN x.grantee = 0 THEN NULL
                    ELSE pg_catalog.pg_get_userbyid(x.grantee)::text END,
               x.privilege_type,
               x.is_grantable
        FROM pg_catalog.pg_class c,
             LATERAL pg_catalog.aclexplode(c.relacl) AS x
        WHERE c.oid = $1 AND x.grantee <> c.relowner
        ORDER BY 1 NULLS FIRST, 2"#;
    let rows = tx.query(SQL, &[&oid]).await?;
    Ok(rows.iter().map(|r| grant_from_row(r, 0)).collect())
}

/// Column-level privileges from `attacl`.
async fn load_column_grants(
    tx: &impl GenericClient,
    oid: u32,
) -> Result<Vec<ColumnGrant>, DbError> {
    const SQL: &str = r#"
        SELECT a.attname::text,
               CASE WHEN x.grantee = 0 THEN NULL
                    ELSE pg_catalog.pg_get_userbyid(x.grantee)::text END,
               x.privilege_type,
               x.is_grantable
        FROM pg_catalog.pg_attribute a
        JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
        CROSS JOIN LATERAL pg_catalog.aclexplode(a.attacl) AS x
        WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped
          AND x.grantee <> c.relowner
        ORDER BY a.attnum, 2 NULLS FIRST, 3"#;
    let rows = tx.query(SQL, &[&oid]).await?;
    Ok(rows
        .iter()
        .map(|r| ColumnGrant {
            column: r.get(0),
            grant: grant_from_row(r, 1),
        })
        .collect())
}

/// Views and materialized views depending (transitively) on `oid`, through
/// the `_RETURN` rules recorded in `pg_depend` / `pg_rewrite`. `level` is the
/// longest dependency path, so dropping in descending and creating in
/// ascending level order always respects dependencies.
const DEPENDENT_VIEWS_SQL: &str = r#"
    WITH RECURSIVE deps(view_oid, level) AS (
        SELECT r.ev_class, 1
        FROM pg_catalog.pg_depend d
        JOIN pg_catalog.pg_rewrite r ON r.oid = d.objid
        WHERE d.classid = 'pg_catalog.pg_rewrite'::pg_catalog.regclass
          AND d.refclassid = 'pg_catalog.pg_class'::pg_catalog.regclass
          AND d.refobjid = $1
          AND r.ev_class <> $1
      UNION
        SELECT r.ev_class, deps.level + 1
        FROM deps
        JOIN pg_catalog.pg_depend d
          ON d.refclassid = 'pg_catalog.pg_class'::pg_catalog.regclass
         AND d.refobjid = deps.view_oid
         AND d.classid = 'pg_catalog.pg_rewrite'::pg_catalog.regclass
        JOIN pg_catalog.pg_rewrite r ON r.oid = d.objid
        WHERE r.ev_class <> deps.view_oid AND deps.level < 64
    ),
    levels AS (
        SELECT view_oid, max(level) AS level FROM deps GROUP BY view_oid
    )
    SELECT v.oid, n.nspname::text, v.relname::text, v.relkind::text, levels.level,
           pg_catalog.pg_get_viewdef(v.oid),
           pg_catalog.pg_get_userbyid(v.relowner)::text,
           COALESCE(v.reloptions, '{}'::text[]),
           CASE WHEN v.reltablespace <> 0 THEN
               (SELECT spcname::text FROM pg_catalog.pg_tablespace WHERE oid = v.reltablespace)
           END,
           v.relispopulated,
           pg_catalog.obj_description(v.oid, 'pg_class')
    FROM levels
    JOIN pg_catalog.pg_class v ON v.oid = levels.view_oid
    JOIN pg_catalog.pg_namespace n ON n.oid = v.relnamespace
    WHERE v.relkind IN ('v', 'm')
    ORDER BY levels.level, n.nspname, v.relname"#;

async fn view_oids(tx: &impl GenericClient, oid: u32) -> Result<Vec<u32>, DbError> {
    let rows = tx.query(DEPENDENT_VIEWS_SQL, &[&oid]).await?;
    Ok(rows.iter().map(|r| r.get(0)).collect())
}

async fn load_dependent_views(
    tx: &impl GenericClient,
    oid: u32,
) -> Result<Vec<ViewDependency>, DbError> {
    const COLUMN_COMMENTS: &str = r#"
        SELECT a.attname::text, pg_catalog.col_description(a.attrelid, a.attnum)
        FROM pg_catalog.pg_attribute a
        WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped
          AND pg_catalog.col_description(a.attrelid, a.attnum) IS NOT NULL
        ORDER BY a.attnum"#;

    let rows = tx.query(DEPENDENT_VIEWS_SQL, &[&oid]).await?;
    let mut views = Vec::with_capacity(rows.len());
    for r in &rows {
        let view_oid: u32 = r.get(0);
        let column_comments = tx
            .query(COLUMN_COMMENTS, &[&view_oid])
            .await?
            .iter()
            .map(|c| (c.get(0), c.get(1)))
            .collect();
        views.push(ViewDependency {
            name: QualifiedName::new(r.get::<_, String>(1), r.get::<_, String>(2)),
            kind: if r.get::<_, &str>(3) == "m" {
                ViewKind::Materialized
            } else {
                ViewKind::View
            },
            level: r.get(4),
            definition: r.get(5),
            owner: r.get(6),
            options: r.get(7),
            tablespace: r.get(8),
            populated: r.get(9),
            comment: r.get(10),
            column_comments,
            grants: load_grants(tx, view_oid).await?,
            indexes: load_indexes(tx, view_oid).await?,
            triggers: load_triggers(tx, view_oid).await?,
        });
    }
    Ok(views)
}

/// Objects with a normal dependency on the table (or on its row type, or on
/// a dependent view) that the generator does not recreate. If any exist,
/// `DROP TABLE ... RESTRICT` would fail, so the UI flags them up front.
async fn load_unhandled_dependencies(
    tx: &impl GenericClient,
    table_oid: u32,
    relations: &[u32],
) -> Result<Vec<String>, DbError> {
    const SQL: &str = r#"
        SELECT DISTINCT pg_catalog.pg_describe_object(d.classid, d.objid, d.objsubid)
        FROM pg_catalog.pg_depend d
        WHERE d.deptype = 'n'
          AND (
                (d.refclassid = 'pg_catalog.pg_class'::pg_catalog.regclass
                 AND d.refobjid = ANY($1))
             OR (d.refclassid = 'pg_catalog.pg_type'::pg_catalog.regclass
                 AND d.refobjid IN (SELECT t.oid FROM pg_catalog.pg_type t WHERE t.typrelid = ANY($1)
                                    UNION
                                    SELECT t.typarray FROM pg_catalog.pg_type t WHERE t.typrelid = ANY($1)))
          )
          -- rules of the table itself and of the dependent views
          AND NOT (d.classid = 'pg_catalog.pg_rewrite'::pg_catalog.regclass
                   AND EXISTS (SELECT 1 FROM pg_catalog.pg_rewrite r
                               WHERE r.oid = d.objid AND r.ev_class = ANY($1)))
          -- own constraints and incoming foreign keys
          AND NOT (d.classid = 'pg_catalog.pg_constraint'::pg_catalog.regclass
                   AND EXISTS (SELECT 1 FROM pg_catalog.pg_constraint c
                               WHERE c.oid = d.objid
                                 AND (c.conrelid = ANY($1)
                                      OR (c.contype = 'f' AND c.confrelid = $2 AND c.conparentid = 0))))
          AND NOT (d.classid = 'pg_catalog.pg_attrdef'::pg_catalog.regclass
                   AND EXISTS (SELECT 1 FROM pg_catalog.pg_attrdef a
                               WHERE a.oid = d.objid AND a.adrelid = ANY($1)))
          AND NOT (d.classid = 'pg_catalog.pg_trigger'::pg_catalog.regclass
                   AND EXISTS (SELECT 1 FROM pg_catalog.pg_trigger t
                               WHERE t.oid = d.objid AND t.tgrelid = ANY($1)))
          AND NOT (d.classid = 'pg_catalog.pg_policy'::pg_catalog.regclass
                   AND EXISTS (SELECT 1 FROM pg_catalog.pg_policy p
                               WHERE p.oid = d.objid AND p.polrelid = ANY($1)))
          AND NOT (d.classid = 'pg_catalog.pg_statistic_ext'::pg_catalog.regclass
                   AND EXISTS (SELECT 1 FROM pg_catalog.pg_statistic_ext s
                               WHERE s.oid = d.objid AND s.stxrelid = ANY($1)))
          AND NOT (d.classid = 'pg_catalog.pg_publication_rel'::pg_catalog.regclass)
          AND NOT (d.classid = 'pg_catalog.pg_class'::pg_catalog.regclass
                   AND (d.objid = ANY($1)
                        OR EXISTS (SELECT 1 FROM pg_catalog.pg_index i
                                   WHERE i.indexrelid = d.objid AND i.indrelid = ANY($1))))
        ORDER BY 1"#;
    let rows = tx.query(SQL, &[&relations, &table_oid]).await?;
    Ok(rows.iter().map(|r| r.get(0)).collect())
}
