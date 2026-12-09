//! End-to-end tests against a real PostgreSQL server.
//!
//! Skipped unless `PG_REORDER_TEST_DSN` is set, e.g.
//!
//! ```text
//! PG_REORDER_TEST_DSN="host=localhost port=5432 user=postgres dbname=postgres" \
//!     cargo test --test live_pg -- --test-threads=1
//! ```
//!
//! The tests create and drop the schemas `rt` and `rt_deps` and the role
//! `rt_reader`; use a throwaway database and a superuser.

use std::time::Duration;

use pg_column_reorder::db::{self, ConnectionParams, DbCommand, DbEvent, ScriptKind, SslMode};
use pg_column_reorder::sql::warnings::{Severity, analyze};
use pg_column_reorder::sql::{Finish, GenerateOptions, generate_migration};
use tokio_postgres::{Client, NoTls};

async fn connect() -> Option<Client> {
    let Ok(dsn) = std::env::var("PG_REORDER_TEST_DSN") else {
        eprintln!("PG_REORDER_TEST_DSN not set; skipping live test");
        return None;
    };
    let (client, connection) = tokio_postgres::connect(&dsn, NoTls).await.expect("connect");
    tokio::spawn(connection);
    Some(client)
}

const FIXTURE: &str = r#"
DROP SCHEMA IF EXISTS rt CASCADE;
DROP PUBLICATION IF EXISTS rt_pub;
CREATE SCHEMA rt;
DO $$ BEGIN CREATE ROLE rt_reader; EXCEPTION WHEN duplicate_object THEN NULL; END $$;
CREATE EXTENSION IF NOT EXISTS btree_gist;

CREATE TYPE rt.mood AS ENUM ('happy', 'sad');
CREATE TABLE rt.parent (id serial PRIMARY KEY, label text);
INSERT INTO rt.parent (label) SELECT 'p' || g FROM generate_series(1, 50) g;

CREATE TABLE rt."Order" (
    flag        boolean NOT NULL DEFAULT false,
    id          bigint GENERATED ALWAYS AS IDENTITY (START WITH 100 INCREMENT BY 3) PRIMARY KEY,
    "user"      text COLLATE "C" NOT NULL,
    qty         integer CHECK (qty >= 0),
    price       numeric(12,2),
    total       numeric GENERATED ALWAYS AS (qty * price) STORED,
    tags        text[] DEFAULT '{}',
    mood        rt.mood,
    parent_id   integer REFERENCES rt.parent(id) ON DELETE SET NULL,
    self_ref    bigint,
    legacy_code integer,
    during      int4range,
    serial_col  serial,
    dropped_me  text,
    CONSTRAINT order_user_qty_key UNIQUE ("user", qty),
    CONSTRAINT no_overlap EXCLUDE USING gist (during WITH &&),
    CONSTRAINT order_self_fk FOREIGN KEY (self_ref) REFERENCES rt."Order"(id)
) WITH (fillfactor = 80);
ALTER TABLE rt."Order" DROP COLUMN dropped_me;

INSERT INTO rt."Order" (flag, "user", qty, price, tags, mood, parent_id, legacy_code, during)
SELECT g % 2 = 0, 'user ' || g, g % 37, (g * 1.25)::numeric(12,2),
       ARRAY['t' || g, 'x'], CASE WHEN g % 3 = 0 THEN 'sad' ELSE 'happy' END::rt.mood,
       (g % 50) + 1, CASE WHEN g % 10 = 0 THEN -g ELSE g END, int4range(g * 10, g * 10 + 5)
FROM generate_series(1, 1000) g;
UPDATE rt."Order" SET self_ref = id - 3 WHERE id > 100 AND id % 2 = 0;
-- the newest row is deleted: the sequence must not hand out its id again
DELETE FROM rt."Order" WHERE id = (SELECT max(id) FROM rt."Order");

ALTER TABLE rt."Order" ADD CONSTRAINT legacy_positive CHECK (legacy_code > 0) NOT VALID;
CREATE INDEX order_qty_idx ON rt."Order" (qty) WHERE qty > 10;
CREATE INDEX order_lower_user_idx ON rt."Order" (lower("user"));
CREATE STATISTICS rt.order_stats (dependencies) ON qty, price FROM rt."Order";
CREATE TABLE rt.child (id integer PRIMARY KEY, order_id bigint REFERENCES rt."Order"(id) ON DELETE CASCADE);
INSERT INTO rt.child SELECT g, 100 + 3 * g FROM generate_series(1, 20) g;

CREATE FUNCTION rt.touch() RETURNS trigger LANGUAGE plpgsql AS
$f$ BEGIN NEW.qty := coalesce(NEW.qty, 0); RETURN NEW; END $f$;
CREATE TRIGGER order_touch BEFORE INSERT ON rt."Order" FOR EACH ROW EXECUTE FUNCTION rt.touch();
CREATE TRIGGER order_touch_upd BEFORE UPDATE ON rt."Order" FOR EACH ROW EXECUTE FUNCTION rt.touch();
ALTER TABLE rt."Order" DISABLE TRIGGER order_touch_upd;
CREATE RULE order_log AS ON DELETE TO rt."Order" DO ALSO NOTIFY order_deleted;

CREATE VIEW rt.v_orders AS SELECT id, "user", qty FROM rt."Order";
CREATE VIEW rt.v_orders_big AS SELECT * FROM rt.v_orders WHERE qty > 5;
CREATE MATERIALIZED VIEW rt.mv_totals AS SELECT "user", sum(total) AS total FROM rt."Order" GROUP BY "user";
CREATE UNIQUE INDEX mv_totals_user ON rt.mv_totals ("user");
COMMENT ON VIEW rt.v_orders IS 'orders view';
COMMENT ON COLUMN rt.v_orders.qty IS 'view qty';

GRANT SELECT, INSERT ON rt."Order" TO rt_reader;
GRANT UPDATE (qty, price) ON rt."Order" TO rt_reader;
GRANT SELECT ON rt.v_orders TO rt_reader;
COMMENT ON TABLE rt."Order" IS 'orders';
COMMENT ON COLUMN rt."Order"."user" IS 'who''s that \ user';
COMMENT ON INDEX rt.order_qty_idx IS 'partial idx';
COMMENT ON CONSTRAINT legacy_positive ON rt."Order" IS 'legacy';
COMMENT ON TRIGGER order_touch ON rt."Order" IS 'touch';

ALTER TABLE rt."Order" ENABLE ROW LEVEL SECURITY;
ALTER TABLE rt."Order" FORCE ROW LEVEL SECURITY;
CREATE POLICY only_happy ON rt."Order" FOR SELECT TO rt_reader USING (mood = 'happy');
CREATE POLICY restrict_ins ON rt."Order" AS RESTRICTIVE FOR INSERT TO PUBLIC WITH CHECK (qty >= 0);

ALTER TABLE rt."Order" ALTER COLUMN tags SET STORAGE EXTERNAL;
ALTER TABLE rt."Order" ALTER COLUMN qty SET STATISTICS 500;
ALTER TABLE rt."Order" ALTER COLUMN price SET (n_distinct = 100);
ALTER TABLE rt."Order" REPLICA IDENTITY FULL;
ALTER TABLE rt."Order" CLUSTER ON order_lower_user_idx;
CREATE PUBLICATION rt_pub FOR TABLE rt."Order" (id, "user", qty) WHERE (qty > 0);
ANALYZE rt."Order";
"#;

/// Everything about the table except physical column order, as sorted text.
const FINGERPRINT: &str = r#"
SELECT string_agg(x, E'\n' ORDER BY x) FROM (
  SELECT 'con ' || conname || ' ' || contype::text || ' ' || pg_get_constraintdef(oid) || ' valid=' || convalidated
         || ' cmt=' || coalesce(obj_description(oid, 'pg_constraint'), '')
    FROM pg_constraint WHERE conrelid = 'rt."Order"'::regclass
  UNION ALL
  SELECT 'incoming ' || conname || ' ' || pg_get_constraintdef(oid)
    FROM pg_constraint WHERE confrelid = 'rt."Order"'::regclass AND conrelid <> confrelid
  UNION ALL
  SELECT 'idx ' || pg_get_indexdef(indexrelid) || ' clustered=' || indisclustered || ' valid=' || indisvalid
         || ' cmt=' || coalesce(obj_description(indexrelid, 'pg_class'), '')
    FROM pg_index WHERE indrelid = 'rt."Order"'::regclass
  UNION ALL
  SELECT 'trg ' || pg_get_triggerdef(oid) || ' ' || tgenabled::text || ' cmt=' || coalesce(obj_description(oid, 'pg_trigger'), '')
    FROM pg_trigger WHERE tgrelid = 'rt."Order"'::regclass AND NOT tgisinternal
  UNION ALL
  SELECT 'rule ' || pg_get_ruledef(oid) FROM pg_rewrite WHERE ev_class = 'rt."Order"'::regclass
  UNION ALL
  SELECT 'pol ' || polname || ' ' || polcmd::text || ' ' || polpermissive || ' ' || polroles::text
         || ' ' || coalesce(pg_get_expr(polqual, polrelid), '') || ' ' || coalesce(pg_get_expr(polwithcheck, polrelid), '')
    FROM pg_policy WHERE polrelid = 'rt."Order"'::regclass
  UNION ALL
  SELECT 'rel acl=' || coalesce(relacl::text, '') || ' rls=' || relrowsecurity || relforcerowsecurity
         || ' ri=' || relreplident::text || ' opts=' || coalesce(reloptions::text, '') || ' owner=' || relowner::regrole
         || ' persistence=' || relpersistence::text || ' cmt=' || coalesce(obj_description(oid, 'pg_class'), '')
    FROM pg_class WHERE oid = 'rt."Order"'::regclass
  UNION ALL
  SELECT 'col ' || attname || ' ' || format_type(atttypid, atttypmod) || ' nn=' || attnotnull
         || ' id=' || attidentity::text || ' gen=' || attgenerated::text || ' def=' || coalesce(pg_get_expr(d.adbin, d.adrelid), '')
         || ' coll=' || attcollation || ' st=' || attstorage::text || ' tgt=' || coalesce(attstattarget::text, '')
         || ' opts=' || coalesce((SELECT string_agg(o, ',' ORDER BY o) FROM unnest(attoptions) o
                                  WHERE o LIKE 'n\_distinct%'), '') || ' acl=' || coalesce(attacl::text, '')
         || ' cmt=' || coalesce(col_description(attrelid, attnum), '')
    FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
   WHERE attrelid = 'rt."Order"'::regclass AND attnum > 0 AND NOT attisdropped
  UNION ALL
  -- extended statistics store their columns in attnum order, so compare as a set
  SELECT 'stat ' || stxname || ' ' || stxkind::text || ' '
         || (SELECT string_agg(attname, ',' ORDER BY attname) FROM pg_attribute
              WHERE attrelid = stxrelid AND attnum = ANY (stxkeys))
    FROM pg_statistic_ext WHERE stxrelid = 'rt."Order"'::regclass
  UNION ALL
  SELECT 'pub ' || pubname || ' ' || coalesce(pg_get_expr(prqual, prrelid), '') || ' '
         || (SELECT string_agg(attname, ',' ORDER BY attname) FROM pg_attribute
              WHERE attrelid = prrelid AND attnum = ANY (prattrs))
    FROM pg_publication_rel r JOIN pg_publication p ON p.oid = r.prpubid WHERE prrelid = 'rt."Order"'::regclass
  UNION ALL
  SELECT 'seq ' || s.relname || ' ' || d.deptype::text || ' inc=' || q.seqincrement || ' start=' || q.seqstart
    FROM pg_depend d JOIN pg_class s ON s.oid = d.objid AND s.relkind = 'S'
    JOIN pg_sequence q ON q.seqrelid = s.oid
   WHERE d.refobjid = 'rt."Order"'::regclass
  UNION ALL
  SELECT 'view ' || c.relname || ' ' || c.relkind::text || ' ' || pg_get_viewdef(c.oid) || ' acl=' || coalesce(c.relacl::text, '')
         || ' cmt=' || coalesce(obj_description(c.oid, 'pg_class'), '') || ' populated=' || c.relispopulated
    FROM pg_class c WHERE c.relnamespace = 'rt'::regnamespace AND c.relkind IN ('v', 'm')
  UNION ALL
  SELECT 'vcol ' || c.relname || '.' || a.attname || ' ' || col_description(c.oid, a.attnum)
    FROM pg_class c JOIN pg_attribute a ON a.attrelid = c.oid
   WHERE c.relnamespace = 'rt'::regnamespace AND c.relkind IN ('v', 'm') AND col_description(c.oid, a.attnum) IS NOT NULL
  UNION ALL
  SELECT 'vidx ' || pg_get_indexdef(i.indexrelid)
    FROM pg_index i JOIN pg_class c ON c.oid = i.indrelid
   WHERE c.relkind = 'm' AND c.relnamespace = 'rt'::regnamespace
) s(x)"#;

/// Order-independent checksum of every row, by column name.
const DATA_CHECKSUM: &str = r#"
SELECT count(*), md5(string_agg(concat_ws('|', id, flag, "user", qty, price, total, tags, mood,
                                          parent_id, self_ref, legacy_code, during, serial_col),
                                ',' ORDER BY id))
FROM rt."Order""#;

async fn column_order(client: &Client) -> Vec<String> {
    client
        .query(
            "SELECT attname::text FROM pg_attribute WHERE attrelid = 'rt.\"Order\"'::regclass \
             AND attnum > 0 AND NOT attisdropped ORDER BY attnum",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect()
}

async fn fingerprint(client: &Client) -> String {
    client.query_one(FINGERPRINT, &[]).await.unwrap().get(0)
}

async fn checksum(client: &Client) -> (i64, String) {
    let r = client.query_one(DATA_CHECKSUM, &[]).await.unwrap();
    (r.get(0), r.get(1))
}

fn diff(before: &str, after: &str) -> String {
    let b: std::collections::BTreeSet<_> = before.lines().collect();
    let a: std::collections::BTreeSet<_> = after.lines().collect();
    let mut out = String::new();
    for l in b.difference(&a) {
        out.push_str(&format!("- {l}\n"));
    }
    for l in a.difference(&b) {
        out.push_str(&format!("+ {l}\n"));
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn reorder_preserves_everything() {
    let Some(mut client) = connect().await else {
        return;
    };
    client.batch_execute(FIXTURE).await.expect("fixture");

    let meta = db::introspect::load_table(&mut client, "rt", "Order")
        .await
        .expect("introspect");
    assert!(
        meta.unhandled_dependencies.is_empty(),
        "unexpected unhandled deps: {:?}",
        meta.unhandled_dependencies
    );
    assert_eq!(meta.dependent_views.len(), 3);
    assert_eq!(meta.incoming_foreign_keys.len(), 1);
    assert_eq!(meta.sequences.len(), 2);
    assert_eq!(meta.dropped_column_count, 1);
    assert!(
        meta.columns.iter().any(|c| c.avg_width.is_some()),
        "pg_stats widths read"
    );

    let original_order = column_order(&client).await;
    let fp_before = fingerprint(&client).await;
    let data_before = checksum(&client).await;
    let next_id_expected: i64 = client
        .query_one(
            "SELECT CASE WHEN is_called THEN last_value + 3 ELSE last_value END FROM rt.\"Order_id_seq\"",
            &[],
        )
        .await
        .unwrap()
        .get(0);

    // Reverse the column order.
    let order: Vec<usize> = (0..meta.columns.len()).rev().collect();
    let warnings = analyze(&meta, &order, Some("postgres"));
    assert!(
        warnings.iter().all(|w| w.severity != Severity::Danger),
        "{warnings:?}"
    );

    // 1) Dry run changes nothing.
    let dry = generate_migration(
        &meta,
        &order,
        &GenerateOptions {
            finish: Finish::Rollback,
            verify_row_count: true,
        },
    )
    .unwrap();
    client.batch_execute(&dry).await.unwrap_or_else(|e| {
        panic!(
            "dry run failed: {}\n{dry}",
            db::format_pg_error(&e, Some(&dry))
        )
    });
    assert_eq!(column_order(&client).await, original_order);
    assert_eq!(fingerprint(&client).await, fp_before);

    // 2) Real migration.
    let sql = generate_migration(&meta, &order, &GenerateOptions::default()).unwrap();
    client.batch_execute(&sql).await.unwrap_or_else(|e| {
        panic!(
            "migration failed: {}\n{sql}",
            db::format_pg_error(&e, Some(&sql))
        )
    });

    let mut expected_order = original_order.clone();
    expected_order.reverse();
    assert_eq!(column_order(&client).await, expected_order);

    let fp_after = fingerprint(&client).await;
    assert!(
        fp_before == fp_after,
        "catalog differs:\n{}",
        diff(&fp_before, &fp_after)
    );
    assert_eq!(checksum(&client).await, data_before, "row data differs");
    let dropped: i64 = client
        .query_one(
            "SELECT count(*) FROM pg_attribute WHERE attrelid = 'rt.\"Order\"'::regclass AND attisdropped",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(dropped, 0, "dropped columns reclaimed");

    // Sequences continue where they were, never reusing ids.
    let new_id: i64 = client
        .query_one(
            "INSERT INTO rt.\"Order\" (\"user\", qty, during) VALUES ('fresh', 1, int4range(1, 2)) RETURNING id",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(new_id, next_id_expected);

    // Constraints are enforced on the new table.
    for (stmt, what) in [
        ("INSERT INTO rt.child VALUES (999, 1)", "incoming FK"),
        (
            "UPDATE rt.\"Order\" SET self_ref = 1 WHERE id = 103",
            "self FK",
        ),
        (
            "INSERT INTO rt.\"Order\" (\"user\", qty) VALUES ('neg', -1)",
            "CHECK",
        ),
        (
            "INSERT INTO rt.\"Order\" (\"user\", qty, legacy_code) VALUES ('legacy', 1, -5)",
            "NOT VALID CHECK on new rows",
        ),
        (
            "INSERT INTO rt.\"Order\" (\"user\", qty, during) VALUES ('ov', 2, int4range(10, 12))",
            "EXCLUDE",
        ),
    ] {
        let r = client.batch_execute(stmt).await;
        assert!(r.is_err(), "{what} not enforced");
    }

    // Views work again and see the data.
    let n: i64 = client
        .query_one("SELECT count(*) FROM rt.v_orders_big", &[])
        .await
        .unwrap()
        .get(0);
    assert!(n > 0);

    // A second migration from freshly introspected metadata also works
    // (catches anything left with temporary names).
    let meta2 = db::introspect::load_table(&mut client, "rt", "Order")
        .await
        .unwrap();
    let order2: Vec<usize> = (0..meta2.columns.len()).rev().collect();
    let sql2 = generate_migration(&meta2, &order2, &GenerateOptions::default()).unwrap();
    client.batch_execute(&sql2).await.unwrap_or_else(|e| {
        panic!(
            "second migration failed: {}",
            db::format_pg_error(&e, Some(&sql2))
        )
    });
    assert_eq!(column_order(&client).await, original_order);

    client
        .batch_execute("DROP SCHEMA rt CASCADE; DROP PUBLICATION IF EXISTS rt_pub;")
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn unhandled_dependencies_are_detected() {
    let Some(mut client) = connect().await else {
        return;
    };
    client
        .batch_execute(
            r#"
            DROP SCHEMA IF EXISTS rt_deps CASCADE;
            CREATE SCHEMA rt_deps;
            CREATE TABLE rt_deps.t (a int, b text);
            CREATE FUNCTION rt_deps.count_t() RETURNS bigint LANGUAGE sql
                BEGIN ATOMIC SELECT count(*) FROM rt_deps.t; END;
            CREATE FUNCTION rt_deps.rows_t() RETURNS SETOF rt_deps.t LANGUAGE sql
                AS 'SELECT * FROM rt_deps.t';
            "#,
        )
        .await
        .unwrap();
    let meta = db::introspect::load_table(&mut client, "rt_deps", "t")
        .await
        .unwrap();
    assert_eq!(
        meta.unhandled_dependencies.len(),
        2,
        "{:?}",
        meta.unhandled_dependencies
    );
    let w = analyze(&meta, &[1, 0], None);
    assert_eq!(w[0].severity, Severity::Danger);

    // The dry run must fail cleanly (DROP TABLE ... RESTRICT) and report why.
    let dry = generate_migration(
        &meta,
        &[1, 0],
        &GenerateOptions {
            finish: Finish::Rollback,
            verify_row_count: true,
        },
    )
    .unwrap();
    let err = client.batch_execute(&dry).await.unwrap_err();
    let msg = db::format_pg_error(&err, Some(&dry));
    assert!(msg.contains("2BP01"), "{msg}"); // dependent_objects_still_exist
    client.batch_execute("ROLLBACK").await.ok();
    client
        .batch_execute("DROP SCHEMA rt_deps CASCADE")
        .await
        .unwrap();
}

/// Drives the same path the UI uses: worker task, channels, `Prefer` TLS
/// negotiation against a server that may not offer TLS, error reporting.
#[tokio::test(flavor = "multi_thread")]
async fn worker_round_trip() {
    let Ok(dsn) = std::env::var("PG_REORDER_TEST_DSN") else {
        return;
    };
    let cfg: tokio_postgres::Config = dsn.parse().unwrap();
    let host = match &cfg.get_hosts()[0] {
        tokio_postgres::config::Host::Tcp(h) => h.clone(),
        #[allow(unreachable_patterns)]
        _ => "localhost".into(),
    };
    let params = ConnectionParams {
        host,
        port: cfg.get_ports().first().copied().unwrap_or(5432),
        database: cfg.get_dbname().unwrap_or("postgres").into(),
        user: cfg.get_user().unwrap_or("postgres").into(),
        password: String::from_utf8(cfg.get_password().unwrap_or_default().to_vec()).unwrap(),
        ssl_mode: SslMode::Prefer,
    };

    let (handle, mut events) = db::spawn_worker(&tokio::runtime::Handle::current(), || {});
    let mut next = async || {
        tokio::time::timeout(Duration::from_secs(30), events.recv())
            .await
            .expect("event timeout")
            .expect("worker alive")
    };

    handle.send(DbCommand::Connect(params));
    let DbEvent::Connected(info) = next().await else {
        panic!("connect failed")
    };
    assert!(info.version_num >= db::MIN_SERVER_VERSION);

    handle.send(DbCommand::ListTables);
    let DbEvent::Tables(Ok(_)) = next().await else {
        panic!("list tables failed")
    };

    handle.send(DbCommand::RunScript {
        kind: ScriptKind::DryRun,
        sql: "BEGIN; SELECT 1; SELEC broken; ROLLBACK;".into(),
    });
    match next().await {
        DbEvent::ScriptFinished {
            kind: ScriptKind::DryRun,
            result: Err(msg),
        } => {
            assert!(msg.contains("42601"), "{msg}"); // syntax_error
            assert!(msg.contains("SELEC broken"), "error line shown: {msg}");
        }
        other => panic!("unexpected {other:?}"),
    }
    // The session is usable again after the failed script.
    handle.send(DbCommand::RunScript {
        kind: ScriptKind::DryRun,
        sql: "BEGIN; SELECT 1; ROLLBACK;".into(),
    });
    let DbEvent::ScriptFinished { result: Ok(_), .. } = next().await else {
        panic!("session broken")
    };

    handle.send(DbCommand::Disconnect);
    let DbEvent::Disconnected(None) = next().await else {
        panic!("disconnect")
    };
}
