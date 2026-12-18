//! Cascade delete end-to-end tests against a real PostgreSQL server.
//!
//! Skipped unless `PG_REORDER_TEST_DSN` is set (see `live_pg.rs`). They
//! create and drop the schema `purge_t`; run them on a throwaway database.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use pg_column_reorder::db::fk_graph::{
    BackupData, BackupFormat, PurgeOp, PurgeRequest, PurgeResponse, ScanResult, Selection,
};
use pg_column_reorder::db::{self, ConnectionParams, DbCommand, DbEvent, DbHandle, SslMode};
use pg_column_reorder::model::purge::{
    DryRunResult, EdgeOverride, FkAction, FkGraph, Impact, Overrides, PurgeStep, RootKey, RowKey,
    Severity, UpdateReason,
};
use pg_column_reorder::sql::purge_generator as generator;
use pg_column_reorder::sql::purge_restore::RestoreHeader;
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
DROP SCHEMA IF EXISTS purge_t CASCADE;
CREATE SCHEMA purge_t;
CREATE TABLE purge_t.application (
    id bigint PRIMARY KEY, status text NOT NULL, created_at timestamptz NOT NULL);
CREATE TABLE purge_t.applicant (
    id bigint PRIMARY KEY,
    application_id bigint NOT NULL REFERENCES purge_t.application ON DELETE RESTRICT,
    name text);
CREATE INDEX ON purge_t.applicant (application_id);
-- Diamond: reached through application and through applicant.
CREATE TABLE purge_t.document (
    id bigint PRIMARY KEY,
    application_id bigint REFERENCES purge_t.application,
    applicant_id bigint REFERENCES purge_t.applicant ON DELETE CASCADE,
    body jsonb,
    UNIQUE (id, application_id));
CREATE INDEX ON purge_t.document (application_id);
CREATE INDEX ON purge_t.document (applicant_id);
-- Composite FK to a unique (non-key) pair.
CREATE TABLE purge_t.attachment (
    id bigint PRIMARY KEY, doc_id bigint, doc_app bigint,
    FOREIGN KEY (doc_id, doc_app) REFERENCES purge_t.document (id, application_id));
-- No key, nullable, ON DELETE SET NULL, no index.
CREATE TABLE purge_t.audit_log (
    application_id bigint REFERENCES purge_t.application ON DELETE SET NULL, note text);
-- Self-reference.
CREATE TABLE purge_t.comment (
    id bigint PRIMARY KEY,
    application_id bigint NOT NULL REFERENCES purge_t.application,
    parent_id bigint REFERENCES purge_t.comment);
-- Composite primary key, mixed-case name.
CREATE TABLE purge_t."Mixed Case" (
    tenant int, "App" bigint REFERENCES purge_t.application, PRIMARY KEY (tenant, "App"));
-- Cycle review <-> review_note, broken through the nullable best_note_id.
CREATE TABLE purge_t.review (
    id bigint PRIMARY KEY,
    application_id bigint NOT NULL REFERENCES purge_t.application,
    best_note_id bigint);
CREATE TABLE purge_t.review_note (
    id bigint PRIMARY KEY, review_id bigint NOT NULL REFERENCES purge_t.review);
ALTER TABLE purge_t.review ADD FOREIGN KEY (best_note_id) REFERENCES purge_t.review_note;
-- Awkward types for the restore script: identity, generated, bytea, floats,
-- arrays, intervals, timestamps, json, quotes, backslashes, newlines.
CREATE TABLE purge_t.typed (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    application_id bigint NOT NULL REFERENCES purge_t.application,
    b bytea, f float8, r real, n numeric, a text[], i interval, ts timestamp,
    tz timestamptz, j json, note text,
    shout text GENERATED ALWAYS AS (upper(note)) STORED);
-- A trigger with a visible side effect.
CREATE TABLE purge_t.deleted_documents (id bigint);
CREATE FUNCTION purge_t.log_delete() RETURNS trigger LANGUAGE plpgsql AS
    $$ BEGIN INSERT INTO purge_t.deleted_documents VALUES (OLD.id); RETURN OLD; END $$;
CREATE TRIGGER document_deleted AFTER DELETE ON purge_t.document
    FOR EACH ROW EXECUTE FUNCTION purge_t.log_delete();
-- A function with a side effect, to prove the filter runs read only.
CREATE FUNCTION purge_t.evil() RETURNS boolean LANGUAGE sql AS
    $$ INSERT INTO purge_t.audit_log VALUES (NULL, 'evil'); SELECT true $$;

INSERT INTO purge_t.application
SELECT g, CASE WHEN g % 2 = 1 THEN 'PENDING' ELSE 'DONE' END, now() - interval '2 years'
FROM generate_series(1, 10) g;
INSERT INTO purge_t.applicant SELECT 100 + g, g, 'applicant ' || g FROM generate_series(1, 10) g;
-- 3 documents per application: one linked to both, one only to the
-- application, one only to the applicant.
INSERT INTO purge_t.document
SELECT 1000 + g, g, 100 + g, jsonb_build_object('n', g) FROM generate_series(1, 10) g
UNION ALL SELECT 2000 + g, g, NULL, NULL FROM generate_series(1, 10) g
UNION ALL SELECT 3000 + g, NULL, 100 + g, NULL FROM generate_series(1, 10) g;
INSERT INTO purge_t.attachment SELECT 5000 + g, 1000 + g, g FROM generate_series(1, 10) g;
INSERT INTO purge_t.audit_log SELECT g, 'log ' || g FROM generate_series(1, 10) g;
INSERT INTO purge_t.audit_log VALUES (NULL, 'unrelated');
-- Comment trees: 1 <- 11 <- 111 under application 1; reply 12 belongs to
-- application 2 but answers comment 1 (reached only through parent_id).
INSERT INTO purge_t.comment VALUES (1, 1, NULL), (11, 1, 1), (111, 1, 11), (2, 2, NULL), (12, 2, 1);
INSERT INTO purge_t."Mixed Case" SELECT t, g FROM generate_series(1, 10) g, generate_series(1, 2) t;
INSERT INTO purge_t.review SELECT g, g, NULL FROM generate_series(1, 10) g;
INSERT INTO purge_t.review_note SELECT 700 + g, g FROM generate_series(1, 10) g;
UPDATE purge_t.review SET best_note_id = 700 + id;
INSERT INTO purge_t.typed (application_id, b, f, r, n, a, i, ts, tz, j, note)
SELECT g, '\x00ff5c27'::bytea, 0.1 + g / 3.0, 1.1, 1e-20 * g, ARRAY['a,b', 'q"x', NULL, 'it''s'],
       interval '1 year 2 mons -3 days 04:05:06.789', '2001-02-03 04:05:06.7',
       '2001-02-03 04:05:06.789+05:30', '{"k": [1, "\\"]}',
       E'line 1\nline ''2'' \\ back ' || g || ' ünï €'
FROM generate_series(1, 10) g;
"#;

async fn setup() -> Option<(Client, String)> {
    let dsn = dsn()?;
    let (client, connection) = tokio_postgres::connect(&dsn, NoTls).await.expect("connect");
    tokio::spawn(connection);
    client.batch_execute(SCHEMA).await.expect("schema");
    Some((client, dsn))
}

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

    fn send(&mut self, op: PurgeOp) -> u64 {
        let request = self.next_request;
        self.next_request += 1;
        self.handle.send(DbCommand::Purge(Box::new(PurgeRequest {
            tab: 1,
            request,
            op,
        })));
        request
    }

    async fn call(&mut self, op: PurgeOp) -> Result<PurgeResponse, String> {
        let id = self.send(op);
        match self.event().await {
            DbEvent::PurgeFinished {
                request, result, ..
            } if request == id => result.map(|b| *b),
            other => panic!("unexpected {other:?}"),
        }
    }

    async fn scan(&mut self, filter: &str, overrides: &Overrides) -> Result<ScanResult, String> {
        match self
            .call(PurgeOp::Scan {
                schema: "purge_t".into(),
                table: "application".into(),
                filter: filter.into(),
                limit: 1000,
                overrides: overrides.clone(),
            })
            .await?
        {
            PurgeResponse::Scanned(s) => Ok(*s),
            other => panic!("unexpected {other:?}"),
        }
    }

    async fn impact(&mut self, selection: &Selection) -> Impact {
        match self.call(PurgeOp::Impact(selection.clone())).await.unwrap() {
            PurgeResponse::Impact(i) => i,
            other => panic!("unexpected {other:?}"),
        }
    }

    async fn run(&mut self, selection: &Selection, commit: bool) -> DryRunResult {
        let plan = generator::plan(&selection.graph, &selection.overrides);
        let script = generator::script(&selection.graph, &plan, &selection.keys);
        match self
            .call(PurgeOp::Run {
                graph: selection.graph.clone(),
                plan: Arc::new(plan),
                script: Arc::new(script),
                commit,
            })
            .await
            .unwrap()
        {
            PurgeResponse::Ran(r) => r,
            other => panic!("unexpected {other:?}"),
        }
    }
}

fn node(graph: &FkGraph, name: &str) -> usize {
    graph
        .nodes
        .iter()
        .position(|n| n.name == name)
        .unwrap_or_else(|| panic!("no table {name}"))
}

fn edge(graph: &FkGraph, name: &str) -> usize {
    graph
        .edges
        .iter()
        .position(|e| e.name == name)
        .unwrap_or_else(|| panic!("no constraint {name}"))
}

async fn fingerprint(client: &Client) -> BTreeMap<String, i64> {
    let mut out = BTreeMap::new();
    for t in [
        "application",
        "applicant",
        "document",
        "attachment",
        "audit_log",
        "comment",
        "\"Mixed Case\"",
        "review",
        "review_note",
        "deleted_documents",
        "typed",
    ] {
        let n: i64 = client
            .query_one(&format!("SELECT count(*) FROM purge_t.{t}"), &[])
            .await
            .unwrap()
            .get(0);
        out.insert(t.to_owned(), n);
    }
    let nulls: i64 = client
        .query_one(
            "SELECT count(*) FROM purge_t.audit_log WHERE application_id IS NULL",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    out.insert("audit_log nulls".into(), nulls);
    out
}

/// Every table's rows as text, order independent.
async fn contents(client: &Client) -> BTreeMap<String, String> {
    let rows = client
        .query(
            "SELECT c.relname::text FROM pg_class c JOIN pg_namespace s ON s.oid = c.relnamespace \
             WHERE s.nspname = 'purge_t' AND c.relkind = 'r' ORDER BY 1",
            &[],
        )
        .await
        .unwrap();
    let mut out = BTreeMap::new();
    for r in rows {
        let table: String = r.get(0);
        let digest: String = client
            .query_one(
                &format!(
                    "SELECT coalesce(string_agg(t::text, E'\\n' ORDER BY t::text), '') \
                     FROM purge_t.{} AS t",
                    pg_column_reorder::sql::ident::quote_ident(&table)
                ),
                &[],
            )
            .await
            .unwrap()
            .get(0);
        out.insert(table, digest);
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn purge_end_to_end() {
    let Some((client, dsn)) = setup().await else {
        return;
    };
    let before = fingerprint(&client).await;
    let mut w = Worker::start(&dsn).await;

    // ---- scan --------------------------------------------------------------------
    let scan = w
        .scan("status = 'PENDING'", &Overrides::new())
        .await
        .unwrap();
    let g = scan.graph.clone();
    assert_eq!(
        scan.keys,
        ["1", "3", "5", "7", "9"].map(|k| vec![k.to_owned()])
    );
    assert!(!scan.truncated);
    assert_eq!(g.nodes[0].name, "application");
    assert_eq!(g.nodes.len(), 10, "{:#?}", g.nodes);

    let audit = node(&g, "audit_log");
    assert_eq!(g.nodes[audit].key, RowKey::Ctid);
    let audit_fk = edge(&g, "audit_log_application_id_fkey");
    let e = &g.edges[audit_fk];
    assert!(e.nullable && !e.indexed && e.on_delete == FkAction::SetNull);
    let applicant_fk = edge(&g, "applicant_application_id_fkey");
    assert!(g.edges[applicant_fk].indexed);
    assert_eq!(g.edges[applicant_fk].on_delete, FkAction::Restrict);
    let mixed = node(&g, "Mixed Case");
    assert_eq!(g.nodes[mixed].key.live_names(), ["tenant", "App"]);
    let attachment_fk = edge(&g, "attachment_doc_id_doc_app_fkey");
    assert_eq!(g.edges[attachment_fk].child_columns, ["doc_id", "doc_app"]);
    assert_eq!(
        g.edges[attachment_fk].parent_columns,
        ["id", "application_id"]
    );
    let document = node(&g, "document");
    assert_eq!(g.nodes[document].delete_triggers, ["document_deleted"]);
    assert!(g.nodes[document].key.columns()[0].sql_type == "bigint");

    let plan = generator::plan(&g, &Overrides::new());
    assert!(!plan.has_blockers(), "{:#?}", plan.warnings);
    assert!(plan.shared[document]);
    assert!(plan.in_cycle[node(&g, "review")]);
    assert!(plan.steps.iter().any(|s| matches!(
        s,
        PurgeStep::Update {
            reason: UpdateReason::CycleBreak,
            ..
        }
    )));
    assert!(
        plan.warnings
            .iter()
            .any(|w| w.severity == Severity::Warning && w.title == "Triggers will fire")
    );

    // 5 applications, 5 applicants, documents: 5 linked to both + 5
    // application-only + 5 applicant-only = 15, 5 attachments, comments
    // 1, 11, 111 and the reply 12 (other application), 10 "Mixed Case"
    // rows, 5 reviews, 5 notes; 5 audit_log rows set to NULL.
    let imp = &scan.impact;
    let count = |name: &str| imp.deleted[node(&g, name)];
    assert_eq!(count("application"), 5);
    assert_eq!(count("applicant"), 5);
    assert_eq!(count("document"), 15);
    assert_eq!(count("attachment"), 5);
    assert_eq!(count("comment"), 4);
    assert_eq!(count("Mixed Case"), 10);
    assert_eq!(count("review"), 5);
    assert_eq!(count("review_note"), 5);
    assert_eq!(count("audit_log"), 0);
    assert_eq!(imp.detached(&plan, audit_fk), 5);
    assert_eq!(fingerprint(&client).await, before, "scan changed data");

    // ---- the filter runs read only and as a single condition ---------------------
    let err = w
        .scan("purge_t.evil()", &Overrides::new())
        .await
        .unwrap_err();
    assert!(err.contains("25006"), "{err}"); // read_only_sql_transaction
    let err = w
        .scan("true; DELETE FROM purge_t.application", &Overrides::new())
        .await
        .unwrap_err();
    assert!(err.contains("Invalid filter"), "{err}");
    assert_eq!(fingerprint(&client).await, before);

    // ---- row previews --------------------------------------------------------------
    let all_keys = Arc::new(scan.keys.clone());
    let selection = Selection {
        graph: g.clone(),
        overrides: Overrides::new(),
        keys: all_keys.clone(),
    };
    let page = match w
        .call(PurgeOp::Rows {
            selection: selection.clone(),
            node: document,
            root_rows: false,
            offset: 10,
            limit: Some(10),
        })
        .await
        .unwrap()
    {
        PurgeResponse::Rows(p) => p,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(page.output.rows.len(), 5, "second page of 15");
    assert_eq!(page.output.columns[0].name, "purge action");
    assert_eq!(page.output.columns[1].name, "id");
    assert_eq!(page.keys[0], ["3001"]);
    let audit_rows = match w
        .call(PurgeOp::Rows {
            selection: selection.clone(),
            node: audit,
            root_rows: false,
            offset: 0,
            limit: None,
        })
        .await
        .unwrap()
    {
        PurgeResponse::Rows(p) => p,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(audit_rows.output.rows.len(), 5);
    assert_eq!(
        audit_rows.output.rows[0][0].text.as_deref(),
        Some("set null: audit_log_application_id_fkey")
    );
    // Root selection view: only the scanned rows, not the self-reference walk.
    let root_rows = match w
        .call(PurgeOp::Rows {
            selection: selection.clone(),
            node: 0,
            root_rows: true,
            offset: 0,
            limit: Some(250),
        })
        .await
        .unwrap()
    {
        PurgeResponse::Rows(p) => p,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(root_rows.keys, *all_keys);

    // ---- backup ----------------------------------------------------------------------
    match w
        .call(PurgeOp::Backup {
            selection: selection.clone(),
            format: BackupFormat::Json,
            header: RestoreHeader::default(),
        })
        .await
        .unwrap()
    {
        PurgeResponse::Backup(BackupData::Json(json)) => {
            let doc: serde_json::Value = serde_json::from_str(&json).unwrap();
            let tables = doc["tables"].as_array().unwrap();
            assert!(
                tables.iter().any(|t| t["table"] == "purge_t.document"
                    && t["rows"].as_array().unwrap().len() == 15)
            );
            assert!(tables.iter().any(|t| t["table"] == "purge_t.audit_log"));
        }
        other => panic!("unexpected {other:?}"),
    }

    // ---- dry run: per-statement counts match the preview, nothing changes ------------
    let dry = w.run(&selection, false).await;
    assert!(dry.error.is_none(), "{:?}", dry.error);
    assert!(!dry.committed);
    for (i, step) in plan.steps.iter().enumerate() {
        let expected = imp.step_rows(&plan, i).unwrap_or(0);
        assert_eq!(dry.step_rows(i), Some(expected), "step {i}: {step:?}");
    }
    assert_eq!(fingerprint(&client).await, before, "dry run changed data");

    // ---- recalculate: keep application 3, detach documents from applicants ------------
    let mut overrides = Overrides::new();
    let doc_applicant = edge(&g, "document_applicant_id_fkey");
    overrides.insert(g.edges[doc_applicant].key(&g), EdgeOverride::SetNull);
    let keys: Vec<RootKey> = ["1", "5", "7", "9"].map(|k| vec![k.to_owned()]).to_vec();
    let chosen = Selection {
        graph: g.clone(),
        overrides: overrides.clone(),
        keys: Arc::new(keys),
    };
    let imp2 = w.impact(&chosen).await;
    let plan2 = generator::plan(&g, &overrides);
    assert_eq!(imp2.deleted[0], 4);
    // Documents of applications 1,5,7,9 only through application_id now: 8.
    assert_eq!(imp2.deleted[document], 8);
    // Applicant-only documents of those applicants are detached: 4.
    assert_eq!(imp2.detached(&plan2, doc_applicant), 4);
    // Documents still go before applicants: their rows reference them.
    let pos = |n: usize| {
        plan2
            .steps
            .iter()
            .position(|s| *s == PurgeStep::Delete { node: n })
            .unwrap()
    };
    assert!(pos(document) < pos(node(&g, "applicant")));

    // ---- restore script ------------------------------------------------------------------
    let restore = match w
        .call(PurgeOp::Backup {
            selection: chosen.clone(),
            format: BackupFormat::Sql,
            header: RestoreHeader::default(),
        })
        .await
        .unwrap()
    {
        PurgeResponse::Backup(BackupData::Sql(sql)) => sql,
        other => panic!("unexpected {other:?}"),
    };
    assert!(restore.contains("OVERRIDING SYSTEM VALUE"), "{restore}");
    assert!(
        !restore.contains("shout"),
        "generated columns are not inserted"
    );
    assert!(
        restore.contains("UPDATE purge_t.audit_log SET application_id = "),
        "{restore}"
    );
    assert!(
        restore.contains("UPDATE purge_t.document SET applicant_id = "),
        "{restore}"
    );
    let before_purge = contents(&client).await;

    // ---- execute ------------------------------------------------------------------------
    let done = w.run(&chosen, true).await;
    assert!(done.error.is_none(), "{:?}", done.error);
    assert!(done.committed);
    for i in 0..plan2.steps.len() {
        assert_eq!(
            done.step_rows(i),
            Some(imp2.step_rows(&plan2, i).unwrap_or(0)),
            "step {i}"
        );
    }
    let after = fingerprint(&client).await;
    assert_eq!(after["application"], 6);
    assert_eq!(after["applicant"], 6);
    assert_eq!(after["document"], 30 - 8);
    assert_eq!(after["deleted_documents"], 8, "the trigger fired per row");
    assert_eq!(after["audit_log"], 11, "audit rows are kept");
    assert_eq!(after["audit_log nulls"], 1 + 4);
    assert_eq!(after["comment"], 5 - 4, "the reply 12 went with comment 1");
    assert_eq!(after["review"], 6);
    assert_eq!(after["review_note"], 6);
    let detached: i64 = client
        .query_one(
            "SELECT count(*) FROM purge_t.document WHERE id > 3000 AND applicant_id IS NULL",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(detached, 4);
    let kept: i64 = client
        .query_one("SELECT count(*) FROM purge_t.application WHERE id = 3", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(kept, 1, "the unchecked row is kept");

    // ---- the restore script (captured before executing) puts everything back -----------
    let after_purge = contents(&client).await;
    assert_ne!(after_purge, before_purge);
    client.batch_execute(&restore).await.unwrap_or_else(|e| {
        panic!(
            "restore failed: {}\n{restore}",
            pg_column_reorder::db::format_pg_error(&e, None)
        )
    });
    // Rows written by the purge's delete trigger are not undone.
    let without_log = |mut m: BTreeMap<String, String>| {
        m.remove("deleted_documents");
        m
    };
    assert_eq!(
        without_log(contents(&client).await),
        without_log(before_purge),
        "the restore brought back every row and foreign key"
    );
    // Purge again: the checks below expect the purged state.
    let redo = w.run(&chosen, true).await;
    assert!(redo.error.is_none(), "{:?}", redo.error);
    assert_eq!(
        without_log(contents(&client).await),
        without_log(after_purge)
    );

    // ---- running the same script again deletes nothing (and fails nothing) -------------
    let again = w.run(&chosen, false).await;
    assert!(again.error.is_none(), "{:?}", again.error);
    assert!(
        again
            .statements
            .iter()
            .filter(|s| s.step.is_some())
            .all(|s| s.rows == 0)
    );

    client
        .batch_execute("DROP SCHEMA purge_t CASCADE")
        .await
        .unwrap();
}

/// A slow filter can be cancelled from the UI.
#[tokio::test(flavor = "multi_thread")]
async fn scan_can_be_cancelled() {
    let Some(dsn) = dsn() else {
        return;
    };
    let mut w = Worker::start(&dsn).await;
    let id = w.send(PurgeOp::Scan {
        schema: "pg_catalog".into(),
        table: "pg_class".into(),
        filter: "pg_sleep(30) IS NOT NULL".into(),
        limit: 10,
        overrides: Overrides::new(),
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    w.handle.cancel_query(id);
    match w.event().await {
        DbEvent::PurgeFinished { result: Err(e), .. } => assert!(e.contains("57014"), "{e}"), // query_canceled
        other => panic!("unexpected {other:?}"),
    }
}
