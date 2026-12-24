//! Key / value remapper end-to-end tests against a real PostgreSQL server.
//!
//! Skipped unless `PG_REORDER_TEST_DSN` is set (see `live_pg.rs`). They
//! create and drop the schema `remap_t`; run them on a throwaway database.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use pg_workbench::db::remap::{RemapLoad, RemapOp, RemapRequest, RemapResponse};
use pg_workbench::db::{self, ConnectionParams, DbCommand, DbEvent, DbHandle, SslMode};
use pg_workbench::model::purge::DryRunResult;
use pg_workbench::model::remap::{Identity, RefAction, RemapTarget};
use pg_workbench::sql::remap_generator::{
    self as generator, Phase, RemapScript, ScriptOptions, StatementKind, TmpStrategy, ValueSpec,
};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_postgres::{Client, NoTls};

fn dsn() -> Option<String> {
    match std::env::var("PG_REORDER_TEST_DSN") {
        Ok(d) => Some(d),
        Err(_) => {
            eprintln!("PG_REORDER_TEST_DSN not set; skipping live test");
            None
        }
    }
}

fn params_from_dsn(dsn: &str) -> ConnectionParams {
    let cfg: tokio_postgres::Config = dsn.parse().unwrap();
    let host = match &cfg.get_hosts()[0] {
        tokio_postgres::config::Host::Tcp(h) => h.clone(),
        #[allow(unreachable_patterns)]
        _ => "localhost".into(),
    };
    ConnectionParams {
        host,
        port: cfg.get_ports().first().copied().unwrap_or(5432),
        database: cfg.get_dbname().unwrap_or("postgres").into(),
        user: cfg.get_user().unwrap_or("postgres").into(),
        password: String::from_utf8(cfg.get_password().unwrap_or_default().to_vec()).unwrap(),
        ssl_mode: SslMode::Prefer,
    }
}

const SCHEMA: &str = r#"
DROP SCHEMA IF EXISTS remap_t CASCADE;
CREATE SCHEMA remap_t;
-- Identity starting at 3 (the "ids accidentally start at 3" case), a
-- self-reference, a unique code and a composite unique key.
CREATE TABLE remap_t.category (
    id int GENERATED ALWAYS AS IDENTITY (START WITH 3) PRIMARY KEY,
    tenant int NOT NULL DEFAULT 1,
    code varchar(8) NOT NULL UNIQUE,
    name text,
    parent_id int REFERENCES remap_t.category (id),
    UNIQUE (tenant, id));
-- Wider type, ON UPDATE CASCADE, an UPDATE trigger.
CREATE TABLE remap_t.product (
    id serial PRIMARY KEY,
    category_id bigint REFERENCES remap_t.category ON UPDATE CASCADE ON DELETE SET NULL,
    title text);
-- The referencing column is the child's primary key (two-phase update),
-- and is itself referenced (a key of a key, deferrable).
CREATE TABLE remap_t.category_info (
    category_id int PRIMARY KEY REFERENCES remap_t.category,
    blurb text);
CREATE TABLE remap_t.info_note (
    id int PRIMARY KEY,
    category_id int NOT NULL
        REFERENCES remap_t.category_info (category_id) DEFERRABLE INITIALLY DEFERRED);
-- Composite foreign key including the column, NOT VALID.
CREATE TABLE remap_t.tagged (tenant int, category_id int, tag text);
ALTER TABLE remap_t.tagged ADD CONSTRAINT tagged_category_fk
    FOREIGN KEY (tenant, category_id) REFERENCES remap_t.category (tenant, id) NOT VALID;
-- References the code, not the id.
CREATE TABLE remap_t.label_ref (code varchar(8) REFERENCES remap_t.category (code), note text);
CREATE TABLE remap_t.update_log (n int);
CREATE FUNCTION remap_t.log_update() RETURNS trigger LANGUAGE plpgsql AS
    $$ BEGIN INSERT INTO remap_t.update_log VALUES (1); RETURN NEW; END $$;
CREATE TRIGGER product_updated AFTER UPDATE ON remap_t.product
    FOR EACH ROW EXECUTE FUNCTION remap_t.log_update();
-- A uuid key.
CREATE TABLE remap_t.thing (id uuid PRIMARY KEY, name text);
CREATE TABLE remap_t.thing_child (thing_id uuid REFERENCES remap_t.thing, n int);

INSERT INTO remap_t.category (code, name) VALUES ('a', 'Alpha'), ('b', 'Beta'), ('c', 'Gamma'), ('d', 'Delta');
UPDATE remap_t.category SET parent_id = 3 WHERE id IN (4, 5);
INSERT INTO remap_t.product (category_id, title) SELECT 3 + g % 4, 'p' || g FROM generate_series(1, 20) g;
INSERT INTO remap_t.category_info VALUES (3, 'x'), (4, 'y'), (6, 'z');
INSERT INTO remap_t.info_note VALUES (1, 3), (2, 6);
INSERT INTO remap_t.tagged VALUES (1, 5, 't1'), (1, 6, 't2');
INSERT INTO remap_t.label_ref VALUES ('a', 'la'), ('b', 'lb'), ('b', 'lb2');
INSERT INTO remap_t.thing VALUES
    ('11111111-1111-4111-8111-111111111111', 'one'),
    ('22222222-2222-4222-8222-222222222222', 'two');
INSERT INTO remap_t.thing_child VALUES
    ('11111111-1111-4111-8111-111111111111', 1),
    ('22222222-2222-4222-8222-222222222222', 2),
    ('22222222-2222-4222-8222-222222222222', 3);
"#;

struct Worker {
    handle: DbHandle,
    events: UnboundedReceiver<DbEvent>,
    next_request: u64,
}

impl Worker {
    async fn start(dsn: &str) -> Self {
        let (handle, events) = db::spawn_worker(&tokio::runtime::Handle::current(), || {});
        let mut w = Self {
            handle,
            events,
            next_request: 1,
        };
        w.handle.send(DbCommand::Connect(params_from_dsn(dsn)));
        let DbEvent::Connected(_) = w.event().await else {
            panic!("connect failed")
        };
        w
    }

    async fn event(&mut self) -> DbEvent {
        tokio::time::timeout(Duration::from_secs(60), self.events.recv())
            .await
            .expect("event timeout")
            .expect("worker alive")
    }

    async fn call(&mut self, op: RemapOp) -> Result<RemapResponse, String> {
        let request = self.next_request;
        self.next_request += 1;
        self.handle.send(DbCommand::Remap(Box::new(RemapRequest {
            tab: 1,
            request,
            op,
        })));
        match self.event().await {
            DbEvent::RemapFinished {
                request: r, result, ..
            } if r == request => result.map(|b| *b),
            other => panic!("unexpected {other:?}"),
        }
    }

    async fn load(&mut self, table: &str, column: Option<&str>) -> RemapLoad {
        self.load_where(table, column, None).await
    }

    async fn load_where(
        &mut self,
        table: &str,
        column: Option<&str>,
        filter: Option<&str>,
    ) -> RemapLoad {
        match self
            .call(RemapOp::Load {
                schema: "remap_t".into(),
                table: table.into(),
                column: column.map(Into::into),
                filter: filter.map(Into::into),
            })
            .await
            .unwrap()
        {
            RemapResponse::Loaded(l) => *l,
            other => panic!("unexpected {other:?}"),
        }
    }

    /// The keys matching `filter` on remap_t.category, sorted.
    async fn scope(&mut self, filter: &str) -> Result<Vec<String>, String> {
        self.call(RemapOp::Scope {
            schema: "remap_t".into(),
            table: "category".into(),
            column: "id".into(),
            filter: filter.into(),
        })
        .await
        .map(|r| match r {
            RemapResponse::Scoped(mut keys) => {
                keys.sort();
                keys
            }
            other => panic!("unexpected {other:?}"),
        })
    }

    async fn run(&mut self, script: &Arc<RemapScript>, commit: bool) -> DryRunResult {
        match self
            .call(RemapOp::Run {
                script: script.clone(),
                commit,
            })
            .await
            .unwrap()
        {
            RemapResponse::Ran(r) => r,
            other => panic!("unexpected {other:?}"),
        }
    }
}

/// Build the script for `inputs` (one per parent row, in row order).
fn build(
    target: &RemapTarget,
    inputs: &[String],
) -> (Arc<RemapScript>, Vec<generator::RemapEntry>) {
    let spec = ValueSpec::of(target);
    let v = generator::validate(&spec, &target.rows, inputs);
    assert!(v.ok(), "{v:?}");
    let map = generator::mapping(&target.rows, &v);
    let used = generator::used_values(target, &v);
    let entries = generator::entries(&spec, TmpStrategy::default_for(target), &map, &used).unwrap();
    let script = generator::script(
        target,
        &entries,
        ScriptOptions {
            resync_sequence: true,
        },
    );
    (Arc::new(script), entries)
}

async fn strings(client: &Client, sql: &str) -> Vec<String> {
    client
        .query(sql, &[])
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .iter()
        .map(|r| r.get(0))
        .collect()
}

/// Every row of the schema's tables as text, by joins on stable columns.
async fn snapshot(client: &Client) -> Vec<String> {
    strings(
        client,
        "SELECT 'cat ' || c.code || ' parent ' || coalesce(p.code, '-') FROM remap_t.category c \
           LEFT JOIN remap_t.category p ON p.id = c.parent_id \
         UNION ALL SELECT 'product ' || pr.title || ' ' || c.code FROM remap_t.product pr \
           JOIN remap_t.category c ON c.id = pr.category_id \
         UNION ALL SELECT 'info ' || i.blurb || ' ' || c.code FROM remap_t.category_info i \
           JOIN remap_t.category c ON c.id = i.category_id \
         UNION ALL SELECT 'note ' || n.id || ' ' || i.blurb FROM remap_t.info_note n \
           JOIN remap_t.category_info i ON i.category_id = n.category_id \
         UNION ALL SELECT 'tag ' || t.tag || ' ' || c.code FROM remap_t.tagged t \
           JOIN remap_t.category c ON c.id = t.category_id AND c.tenant = t.tenant \
         UNION ALL SELECT 'label ' || l.note || ' ' || c.name FROM remap_t.label_ref l \
           JOIN remap_t.category c ON c.code = l.code \
         UNION ALL SELECT 'thing ' || c.n || ' ' || t.name FROM remap_t.thing_child c \
           JOIN remap_t.thing t ON t.id = c.thing_id \
         ORDER BY 1",
    )
    .await
}

async fn constraints(client: &Client) -> BTreeSet<String> {
    strings(
        client,
        "SELECT c.conrelid::regclass::text || ' ' || c.conname || ' ' || \
                pg_get_constraintdef(c.oid) || ' validated=' || c.convalidated \
         FROM pg_constraint c JOIN pg_namespace n ON n.oid = c.connamespace \
         WHERE n.nspname = 'remap_t'",
    )
    .await
    .into_iter()
    .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn remap_end_to_end() {
    let Some(dsn) = dsn() else {
        return;
    };
    let (client, connection) = tokio_postgres::connect(&dsn, NoTls).await.expect("connect");
    tokio::spawn(connection);
    client.batch_execute(SCHEMA).await.expect("schema");
    let mut w = Worker::start(&dsn).await;
    let before = snapshot(&client).await;
    let defs = constraints(&client).await;

    // ---- introspection ---------------------------------------------------------------
    let load = w.load("category", None).await;
    let names: Vec<&str> = load.candidates.iter().map(|c| c.column.as_str()).collect();
    assert_eq!(names, ["id", "code"], "single-column keys only");
    assert!(load.candidates[0].primary);
    let t = load.target.expect("target");
    let cols: Vec<String> = t.columns.iter().map(|c| c.display()).collect();
    assert_eq!(cols[0], "remap_t.category.id");
    for expected in [
        "remap_t.category.parent_id",
        "remap_t.product.category_id",
        "remap_t.category_info.category_id",
        "remap_t.tagged.category_id",
        "remap_t.info_note.category_id",
    ] {
        assert!(
            cols.contains(&expected.to_owned()),
            "{expected} in {cols:?}"
        );
    }
    assert_eq!(t.columns.len(), 6, "{cols:?}");
    let col = |name: &str| t.columns.iter().position(|c| c.display() == name).unwrap();
    let info = col("remap_t.category_info.category_id");
    let note = col("remap_t.info_note.category_id");
    let product = col("remap_t.product.category_id");
    assert_eq!(t.columns[note].depth, 2, "a key of a key");
    assert!(t.columns[info].two_phase());
    assert!(!t.columns[product].two_phase());
    assert_eq!(t.columns[0].identity, Identity::Always);
    assert_eq!(t.columns[product].update_triggers, ["product_updated"]);
    assert_eq!(t.sequence.as_deref(), Some("remap_t.category_id_seq"));
    assert_eq!(t.fks.len(), 5);
    let cascade = t.fks.iter().find(|f| f.child_table == "product").unwrap();
    assert_eq!(cascade.on_update, RefAction::Cascade);
    assert!(
        cascade
            .definition
            .contains("REFERENCES remap_t.category(id)")
    );
    let tagged = t
        .fks
        .iter()
        .find(|f| f.name == "tagged_category_fk")
        .unwrap();
    assert!(
        tagged.definition.ends_with("NOT VALID"),
        "{}",
        tagged.definition
    );
    assert_eq!(t.context_names[..2], ["name", "code"]);
    let values: Vec<&str> = t.rows.iter().filter_map(|r| r.value.as_deref()).collect();
    assert_eq!(values, ["3", "4", "5", "6"]);
    // products, children, info, and the note on that info (a key of a key)
    assert_eq!(t.total_refs("3"), 5 + 2 + 1 + 1);
    assert_eq!(t.refs_of(note, "6"), 1);

    // ---- overlapping renumber 3..6 -> 1..4: dry run -----------------------------------
    let spec = ValueSpec::of(&t);
    let all: Vec<usize> = (0..t.rows.len()).collect();
    let inputs: Vec<String> = generator::renumber(&spec, &t.rows, &all, 1, 1)
        .unwrap()
        .into_iter()
        .map(|(_, v)| v)
        .collect();
    let (script, entries) = build(&t, &inputs);
    let dry = w.run(&script, false).await;
    assert!(dry.error.is_none(), "{:?}", dry.error);
    assert!(!dry.committed);
    for (i, st) in script.statements.iter().enumerate() {
        if let StatementKind::Update { column, phase } = st.kind
            && phase != Phase::ToTemp
        {
            assert_eq!(
                dry.step_rows(i),
                Some(generator::expected_rows(&t, &entries, column)),
                "{}",
                st.comment
            );
        }
    }
    assert_eq!(snapshot(&client).await, before, "the dry run changed data");
    assert_eq!(constraints(&client).await, defs);

    // ---- execute ------------------------------------------------------------------------
    let done = w.run(&script, true).await;
    assert!(done.error.is_none(), "{:?}", done.error);
    assert!(done.committed);
    assert_eq!(
        snapshot(&client).await,
        before,
        "every reference follows its row"
    );
    assert_eq!(
        constraints(&client).await,
        defs,
        "constraints recreated exactly"
    );
    let ids = strings(
        &client,
        "SELECT code || '=' || id FROM remap_t.category ORDER BY id",
    )
    .await;
    assert_eq!(ids, ["a=1", "b=2", "c=3", "d=4"]);
    let identity: String = client
        .query_one(
            "SELECT attidentity::text FROM pg_attribute \
             WHERE attrelid = 'remap_t.category'::regclass AND attname = 'id'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(identity, "a", "GENERATED ALWAYS restored");
    let next: i32 = client
        .query_one(
            "INSERT INTO remap_t.category (code) VALUES ('e') RETURNING id",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(next, 5, "the sequence continues after the new maximum");
    let fired: i64 = client
        .query_one("SELECT count(*) FROM remap_t.update_log", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(fired, 20, "the product UPDATE trigger fired once per row");

    // ---- swap two codes (varchar) ---------------------------------------------------------
    let before = snapshot(&client).await;
    let t = w.load("category", Some("code")).await.target.unwrap();
    assert_eq!(t.target().column, "code");
    assert_eq!(t.columns.len(), 2, "label_ref.code");
    let inputs: Vec<String> = t
        .rows
        .iter()
        .map(|r| match r.value.as_deref() {
            Some("a") => "b".to_owned(),
            Some("b") => "a".to_owned(),
            v => v.unwrap().to_owned(),
        })
        .collect();
    let (script, _) = build(&t, &inputs);
    let done = w.run(&script, true).await;
    assert!(done.error.is_none(), "{:?}", done.error);
    // Rows referencing the code follow it: label "la" pointed at Alpha
    // (code a), and still does (Alpha now has code b). Rows referencing the
    // id are unaffected.
    let labels = |s: Vec<String>| -> Vec<String> {
        s.into_iter().filter(|l| l.starts_with("label ")).collect()
    };
    let after = snapshot(&client).await;
    assert_eq!(labels(after.clone()), labels(before.clone()));
    assert_eq!(labels(after.clone()).len(), 3);
    assert_ne!(after, before, "products show the swapped codes");
    let codes = strings(
        &client,
        "SELECT name || '=' || code FROM remap_t.category WHERE id <= 2 ORDER BY id",
    )
    .await;
    assert_eq!(codes, ["Alpha=b", "Beta=a"]);

    // ---- swap two uuids (random temporaries) ---------------------------------------------
    let before = snapshot(&client).await;
    let t = w.load("thing", None).await.target.unwrap();
    let mut inputs: Vec<String> = t.rows.iter().map(|r| r.value.clone().unwrap()).collect();
    inputs.swap(0, 1);
    let (script, _) = build(&t, &inputs);
    let done = w.run(&script, true).await;
    assert!(done.error.is_none(), "{:?}", done.error);
    assert_eq!(snapshot(&client).await, before);
    let one = strings(
        &client,
        "SELECT id::text FROM remap_t.thing WHERE name = 'one'",
    )
    .await;
    assert_eq!(one, ["22222222-2222-4222-8222-222222222222"]);

    // ---- WHERE filter: only the matching rows are in scope ---------------------------------
    // Ids are 1..5 now (5 is the row added to check the sequence). The load brings the scope of its filter, in the same
    // snapshot; a trailing comment is fine.
    let load = w
        .load_where("category", None, Some("id >= 3 -- the last two"))
        .await;
    let mut keys = load.scope.expect("scope").expect("filter ok");
    keys.sort();
    assert_eq!(keys, ["3", "4", "5"]);
    // Subqueries and the table name as qualifier work.
    assert_eq!(
        w.scope("category.id IN (SELECT category_id FROM remap_t.product WHERE title = 'p2')")
            .await
            .unwrap(),
        ["3"]
    );
    // Rejected before it reaches the server, or by the server.
    let err = w
        .scope("true; DELETE FROM remap_t.product")
        .await
        .unwrap_err();
    assert!(err.contains("Invalid filter"), "{err}");
    let err = w.scope("no_such_column = 1").await.unwrap_err();
    assert!(err.contains("no_such_column"), "{err}");
    // Read only: a filter with a side effect fails.
    let before_seq: Vec<String> = strings(
        &client,
        "SELECT last_value::text FROM remap_t.category_id_seq",
    )
    .await;
    let err = w
        .scope("nextval('remap_t.category_id_seq') > 0")
        .await
        .unwrap_err();
    assert!(err.contains("read-only"), "{err}");
    assert_eq!(
        strings(
            &client,
            "SELECT last_value::text FROM remap_t.category_id_seq"
        )
        .await,
        before_seq
    );
    // A broken filter doesn't break the load itself.
    let load = w.load_where("category", None, Some("nope > 1")).await;
    assert!(load.target.is_some());
    assert!(load.scope.unwrap().is_err());

    // Open a gap at 3: shift the rows in scope (id >= 3) up by one.
    let t = load.target.unwrap();
    let scoped: Vec<usize> = (0..t.rows.len())
        .filter(|&i| keys.iter().any(|k| Some(k) == t.rows[i].value.as_ref()))
        .collect();
    let mut inputs: Vec<String> = t.rows.iter().map(|r| r.value.clone().unwrap()).collect();
    generator::shift(&mut inputs, &scoped, 1);
    assert_eq!(inputs, ["1", "2", "4", "5", "6"]);
    let (script, _) = build(&t, &inputs);
    let done = w.run(&script, true).await;
    assert!(done.error.is_none(), "{:?}", done.error);
    assert_eq!(
        strings(
            &client,
            "SELECT coalesce(name, code) || '=' || id FROM remap_t.category ORDER BY id"
        )
        .await,
        ["Alpha=1", "Beta=2", "Gamma=4", "Delta=5", "e=6"]
    );
    assert_eq!(
        strings(
            &client,
            "SELECT count(*)::text FROM remap_t.product WHERE category_id = 3"
        )
        .await,
        ["0"]
    );

    // ---- a stale script stops at the guard and changes nothing ----------------------------
    let t = w.load("category", None).await.target.unwrap();
    let inputs: Vec<String> = t
        .rows
        .iter()
        .map(|r| {
            let v: i64 = r.value.as_deref().unwrap().parse().unwrap();
            (v + 10).to_string()
        })
        .collect();
    let (script, entries) = build(&t, &inputs);
    let tmp: i64 = entries[0].tmp.parse().unwrap();
    client
        .batch_execute(&format!(
            "INSERT INTO remap_t.category (id, code) OVERRIDING SYSTEM VALUE VALUES ({tmp}, 'zz')"
        ))
        .await
        .unwrap();
    let before = snapshot(&client).await;
    let stale = w.run(&script, true).await;
    let err = stale.error.expect("guard");
    assert!(err.contains("temporary value is already in use"), "{err}");
    assert!(!stale.committed);
    assert_eq!(snapshot(&client).await, before);

    client
        .batch_execute("DROP SCHEMA remap_t CASCADE")
        .await
        .unwrap();
}
