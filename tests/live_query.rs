//! Query dashboard end-to-end tests against a real PostgreSQL server.
//!
//! Skipped unless `PG_REORDER_TEST_DSN` is set (see `live_pg.rs`). They only
//! create temporary tables.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use pg_column_reorder::db::{self, ConnectionParams, DbCommand, DbEvent, ScriptKind, SslMode};
use pg_column_reorder::query::executor::execute;
use pg_column_reorder::query::{QueryOutput, QueryRequest, compile};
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

async fn connect() -> Option<Client> {
    let (client, connection) = tokio_postgres::connect(&dsn()?, NoTls)
        .await
        .expect("connect");
    tokio::spawn(connection);
    Some(client)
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

/// Compile `template`, bind `inputs` and run it.
async fn run(
    client: &mut Client,
    template: &str,
    inputs: &[(&str, &str)],
    read_only: bool,
    max_rows: usize,
) -> Result<QueryOutput, String> {
    let compiled = compile(template).map_err(|e| e.to_string())?;
    let inputs: BTreeMap<String, String> = inputs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    let params = compiled.bind(&inputs).map_err(|e| format!("{e:?}"))?;
    let request = QueryRequest {
        tab: 1,
        request: 1,
        sql: compiled.sql.clone(),
        types: compiled.params.iter().map(|p| p.ty).collect(),
        params,
        read_only,
        max_rows,
    };
    execute(client, &request).await
}

fn texts(out: &QueryOutput, row: usize) -> Vec<Option<&str>> {
    out.rows[row].iter().map(|c| c.text.as_deref()).collect()
}

/// Every value is selected twice: decoded from binary by us, and rendered
/// by the server's own output function (`concat` calls it; a `::text` cast
/// differs for some types, e.g. it trims `char(n)` padding). Both must read
/// the same.
#[tokio::test(flavor = "multi_thread")]
async fn decoding_matches_server_text_output() {
    let Some(mut client) = connect().await else {
        return;
    };
    client
        .batch_execute(
            "SET TimeZone = 'UTC'; SET IntervalStyle = 'postgres'; SET DateStyle = 'ISO, YMD'; \
             SET bytea_output = 'hex'; SET extra_float_digits = 1;
             DROP TYPE IF EXISTS pg_temp.mood; DROP DOMAIN IF EXISTS pg_temp.posint;
             CREATE TYPE pg_temp.mood AS ENUM ('happy', 'sad');
             CREATE DOMAIN pg_temp.posint AS int4 CHECK (VALUE > 0);
             CREATE TYPE pg_temp.pair AS (a int4, b text);",
        )
        .await
        .unwrap();
    let exprs = [
        "42::int2",
        "-7::int4",
        "9007199254740993::int8",
        "1.5::float4",
        "0.1::float8",
        "'NaN'::float8",
        "'-Infinity'::float8",
        "123.4500::numeric",
        "-0.0012::numeric",
        "'NaN'::numeric",
        "1e20::numeric",
        "0::numeric(10,3)",
        "'héllo ✓'::text",
        "'x'::varchar(5)",
        "'ab'::char(4)",
        "'nm'::name",
        "'a'::\"char\"",
        "'\\xdeadbeef'::bytea",
        "'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid",
        "'2024-02-29'::date",
        "'infinity'::date",
        "'0001-12-31 BC'::date",
        "'2024-02-29 13:05:07.25'::timestamp",
        "'2024-02-29 13:05:07.25+05'::timestamptz",
        "'13:05:07.5'::time",
        "'13:05:07+05:30'::timetz",
        "'1 year 2 mons 3 days 01:02:03.5'::interval",
        "'-1 day'::interval",
        "'-00:01:00'::interval",
        "'192.168.0.1'::inet",
        "'10.0.0.0/24'::cidr",
        "'::1'::inet",
        "'2001:db8::/32'::cidr",
        "'08:00:2b:01:02:03'::macaddr",
        "B'1011'::bit(4)",
        "B'101'::varbit",
        "'{\"a\": [1, 2]}'::json",
        "'{\"a\": [1, 2]}'::jsonb",
        "ARRAY[1, 2, NULL]::int4[]",
        "ARRAY['a', 'b c', '', 'NULL', 'q\"x']::text[]",
        "'{{1,2},{3,4}}'::int4[]",
        "'[0:1]={7,8}'::int4[]",
        "'{}'::text[]",
        "'[1,10)'::int4range",
        "'empty'::int4range",
        "'(,5]'::int4range",
        "'[1.5,2.5]'::numrange",
        "'[2024-01-01 00:00:00+00,2024-02-01 00:00:00+00)'::tstzrange",
        "'{[1,3), [5,7)}'::int4multirange",
        "ROW(1, 'a b', NULL)",
        "ROW(2, 'x')::pg_temp.pair",
        "'sad'::pg_temp.mood",
        "5::pg_temp.posint",
        "'0/16B3748'::pg_lsn",
        "'(0,1)'::tid",
        "point(1.5, 2)",
        "'<a>x</a>'::xml",
        "1259::oid",
        "'$.a'::jsonpath",
    ];
    let sql = format!(
        "SELECT {}",
        exprs
            .iter()
            .map(|e| format!("{e}, concat({e})"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let out = run(&mut client, &sql, &[], true, 10).await.unwrap();
    let row = texts(&out, 0);
    let mut mismatches = Vec::new();
    for (i, e) in exprs.iter().enumerate() {
        let (ours, server) = (row[2 * i], row[2 * i + 1]);
        if ours != server {
            mismatches.push(format!("{e}: decoded {ours:?}, server says {server:?}"));
        }
    }
    assert!(mismatches.is_empty(), "\n{}", mismatches.join("\n"));
    // timestamptz follows the session's TimeZone, including DST.
    for zone in ["Asia/Kolkata", "America/New_York", "Australia/Lord_Howe"] {
        client
            .batch_execute(&format!("SET TimeZone = '{zone}'"))
            .await
            .unwrap();
        let tz_exprs = [
            "'2024-01-15 12:00:00+00'::timestamptz",
            "'2024-07-15 12:00:00.5+00'::timestamptz",
            "'1900-01-01 00:00:00+00'::timestamptz",
        ];
        let sql = format!(
            "SELECT {}",
            tz_exprs
                .iter()
                .map(|e| format!("{e}, concat({e})"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let out = run(&mut client, &sql, &[], true, 10).await.unwrap();
        let row = texts(&out, 0);
        for (i, e) in tz_exprs.iter().enumerate() {
            assert_eq!(row[2 * i], row[2 * i + 1], "{e} in {zone}");
        }
    }

    // Numbers carry a numeric sort key.
    assert_eq!(out.rows[0][0].num, Some(42.0));

    // Booleans are spelled out (the output function says t / f).
    let out = run(&mut client, "SELECT true, false, NULL::bool", &[], true, 10)
        .await
        .unwrap();
    assert_eq!(texts(&out, 0), [Some("true"), Some("false"), None]);
}

#[tokio::test(flavor = "multi_thread")]
async fn typed_parameters_round_trip() {
    let Some(mut client) = connect().await else {
        return;
    };
    let template = "SELECT {{t}} || '!', {{i:int}} + 1, {{n:numeric}} * 2, {{f:float}} / 2, \
                    NOT {{b:bool}}, {{d:date}} + 1, {{u:uuid}}::text, {{z:text}} = '', \
                    {{exact:numeric}}, pg_typeof({{i:int}})::text, {{i}} = {{i:int}}, \
                    {{nd:date}} IS NULL";
    let out = run(
        &mut client,
        template,
        &[
            ("t", "hi"),
            ("i", "41"),
            ("n", "12.345"),
            ("f", "0.5"),
            ("b", "false"),
            ("d", "2024-02-29"),
            ("u", "A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11"),
            ("z", ""),
            ("exact", "-123456789012345678901234567890.000123456789"),
            ("nd", ""),
        ],
        true,
        10,
    )
    .await
    .unwrap();
    assert_eq!(
        texts(&out, 0),
        [
            Some("hi!"),
            Some("42"),
            Some("24.690"),
            Some("0.25"),
            Some("true"),
            Some("2024-03-01"),
            Some("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"),
            Some("true"),
            Some("-123456789012345678901234567890.000123456789"),
            Some("bigint"),
            Some("true"),
            Some("true"),
        ]
    );

    // Injection attempts are just values.
    let out = run(
        &mut client,
        "SELECT {{t}} AS v",
        &[("t", "x'); DROP TABLE pg_class; --")],
        true,
        10,
    )
    .await
    .unwrap();
    assert_eq!(texts(&out, 0), [Some("x'); DROP TABLE pg_class; --")]);

    // Server-side type errors are reported, and the session stays usable.
    let err = run(&mut client, "SELECT 1 + {{t}}", &[("t", "1")], true, 10)
        .await
        .unwrap_err();
    assert!(err.contains("42883"), "{err}"); // undefined_function: integer + text
    let out = run(&mut client, "SELECT 1", &[], true, 10).await.unwrap();
    assert_eq!(texts(&out, 0), [Some("1")]);
}

#[tokio::test(flavor = "multi_thread")]
async fn read_only_guard_and_row_limit() {
    let Some(mut client) = connect().await else {
        return;
    };
    // Read-only: writes are refused by the server.
    let err = run(
        &mut client,
        "CREATE TEMP TABLE ro_test (a int)",
        &[],
        true,
        10,
    )
    .await
    .unwrap_err();
    assert!(err.contains("25006"), "{err}"); // read_only_sql_transaction

    // Write mode commits; affected row counts are reported. (A real table:
    // PostgreSQL lets read-only transactions write to temporary tables.)
    run(
        &mut client,
        "DROP TABLE IF EXISTS public.dashboard_rw_test",
        &[],
        false,
        10,
    )
    .await
    .unwrap();
    run(
        &mut client,
        "CREATE TABLE public.dashboard_rw_test (a int)",
        &[],
        false,
        10,
    )
    .await
    .unwrap();
    let out = run(
        &mut client,
        "INSERT INTO public.dashboard_rw_test SELECT generate_series(1, {{n:int}})",
        &[("n", "7")],
        false,
        10,
    )
    .await
    .unwrap();
    assert!(out.columns.is_empty());
    assert_eq!(out.rows_affected, Some(7));
    assert!(!out.read_only);
    let err = run(
        &mut client,
        "DELETE FROM public.dashboard_rw_test",
        &[],
        true,
        10,
    )
    .await
    .unwrap_err();
    assert!(err.contains("25006"), "{err}");
    let out = run(
        &mut client,
        "SELECT count(*) FROM public.dashboard_rw_test",
        &[],
        true,
        10,
    )
    .await
    .unwrap();
    assert_eq!(
        texts(&out, 0),
        [Some("7")],
        "the read-only DELETE changed nothing"
    );
    run(
        &mut client,
        "DROP TABLE public.dashboard_rw_test",
        &[],
        false,
        10,
    )
    .await
    .unwrap();

    // Row limit: stops on the server, flags truncation.
    let out = run(
        &mut client,
        "SELECT g FROM generate_series(1, 100) g",
        &[],
        true,
        10,
    )
    .await
    .unwrap();
    assert_eq!(out.rows.len(), 10);
    assert!(out.truncated);
    assert_eq!(out.rows_affected, None);
    let out = run(
        &mut client,
        "SELECT g FROM generate_series(1, 100) g",
        &[],
        true,
        100,
    )
    .await
    .unwrap();
    assert_eq!(out.rows.len(), 100);
    assert!(!out.truncated);
    assert_eq!(out.rows_affected, Some(100));
    assert_eq!(out.columns[0].name, "g");
    assert_eq!(out.columns[0].type_name, "int4");
}

/// The UI path: worker, pooled sessions, concurrent runs, cancellation.
#[tokio::test(flavor = "multi_thread")]
async fn worker_runs_queries_concurrently_and_cancels() {
    let Some(dsn) = dsn() else {
        return;
    };
    let (handle, mut events) = db::spawn_worker(&tokio::runtime::Handle::current(), || {});
    let mut next = async || {
        tokio::time::timeout(Duration::from_secs(30), events.recv())
            .await
            .expect("event timeout")
            .expect("worker alive")
    };
    handle.send(DbCommand::Connect(params_from_dsn(&dsn)));
    let DbEvent::Connected(_) = next().await else {
        panic!("connect failed")
    };

    let request = |tab: u64, request: u64, sql: &str| {
        DbCommand::RunQuery(Box::new(QueryRequest {
            tab,
            request,
            sql: sql.into(),
            types: Vec::new(),
            params: Vec::new(),
            read_only: true,
            max_rows: 100,
        }))
    };

    // Two 1-second queries finish together, not one after the other, and
    // the main session stays free for introspection meanwhile.
    let started = Instant::now();
    handle.send(request(1, 10, "SELECT pg_sleep(1), 'a'"));
    handle.send(request(2, 20, "SELECT pg_sleep(1), 'b'"));
    handle.send(DbCommand::ListTables);
    let mut finished = Vec::new();
    let mut tables_at = None;
    while finished.len() < 2 || tables_at.is_none() {
        match next().await {
            DbEvent::QueryFinished {
                tab,
                request,
                result,
            } => {
                let out = result.unwrap();
                finished.push((tab, request, out.rows[0][1].text.clone()));
            }
            DbEvent::Tables(Ok(_)) => tables_at = Some(started.elapsed()),
            other => panic!("unexpected {other:?}"),
        }
    }
    let elapsed = started.elapsed();
    finished.sort();
    assert_eq!(
        finished,
        [(1, 10, Some("a".into())), (2, 20, Some("b".into()))]
    );
    assert!(
        elapsed < Duration::from_millis(1800),
        "ran serially: {elapsed:?}"
    );
    assert!(
        tables_at.unwrap() < Duration::from_millis(900),
        "introspection waited for the dashboard queries"
    );

    // Cancel one run; the other session keeps working.
    let started = Instant::now();
    handle.send(request(3, 30, "SELECT pg_sleep(20)"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    handle.cancel_query(30);
    match next().await {
        DbEvent::QueryFinished {
            request: 30,
            result: Err(e),
            ..
        } => assert!(e.contains("57014"), "{e}"), // query_canceled
        other => panic!("unexpected {other:?}"),
    }
    assert!(started.elapsed() < Duration::from_secs(5));
    handle.send(request(
        3,
        31,
        "SELECT current_setting('transaction_read_only')",
    ));
    match next().await {
        DbEvent::QueryFinished {
            request: 31,
            result: Ok(out),
            ..
        } => assert_eq!(out.rows[0][0].text.as_deref(), Some("on")),
        other => panic!("unexpected {other:?}"),
    }

    // Session state is reset between runs on a pooled session.
    handle.send(request(
        4,
        40,
        "SELECT set_config('search_path', 'nowhere', false)",
    ));
    let DbEvent::QueryFinished { result: Ok(_), .. } = next().await else {
        panic!("set_config failed")
    };
    handle.send(request(4, 41, "SELECT current_setting('search_path')"));
    match next().await {
        DbEvent::QueryFinished {
            request: 41,
            result: Ok(out),
            ..
        } => assert_ne!(out.rows[0][0].text.as_deref(), Some("nowhere")),
        other => panic!("unexpected {other:?}"),
    }

    // Disconnected: queries fail cleanly.
    handle.send(DbCommand::Disconnect);
    let DbEvent::Disconnected(None) = next().await else {
        panic!("disconnect")
    };
    handle.send(request(5, 50, "SELECT 1"));
    match next().await {
        DbEvent::QueryFinished {
            request: 50,
            result: Err(e),
            ..
        } => assert!(e.contains("not connected"), "{e}"),
        other => panic!("unexpected {other:?}"),
    }
}

/// Sessions closed by the server (`idle_session_timeout`, terminated
/// backends) are reopened on next use while auto-reconnect is on.
#[tokio::test(flavor = "multi_thread")]
async fn closed_sessions_are_reopened() {
    let Some(dsn) = dsn() else {
        return;
    };
    let (handle, mut events) = db::spawn_worker(&tokio::runtime::Handle::current(), || {});
    let mut next = async || {
        tokio::time::timeout(Duration::from_secs(30), events.recv())
            .await
            .expect("event timeout")
            .expect("worker alive")
    };
    let script = |sql: &str| DbCommand::RunScript {
        kind: ScriptKind::DryRun,
        sql: sql.into(),
    };
    let query = |request: u64, sql: &str| {
        DbCommand::RunQuery(Box::new(QueryRequest {
            tab: 1,
            request,
            sql: sql.into(),
            types: Vec::new(),
            params: Vec::new(),
            read_only: true,
            max_rows: 10,
        }))
    };
    handle.send(DbCommand::Connect(params_from_dsn(&dsn)));
    let DbEvent::Connected(_) = next().await else {
        panic!("connect failed")
    };

    // The main session times out while idle: reported as closed, not lost.
    handle.send(script("SET idle_session_timeout = '300ms'"));
    let DbEvent::ScriptFinished { result: Ok(_), .. } = next().await else {
        panic!("SET failed")
    };
    match next().await {
        DbEvent::SessionClosed(reason) => assert!(reason.contains("57P05"), "{reason}"),
        other => panic!("unexpected {other:?}"),
    }
    // The next command reopens it and succeeds.
    handle.send(DbCommand::ListTables);
    let DbEvent::Reconnecting = next().await else {
        panic!("expected Reconnecting")
    };
    let DbEvent::Reconnected(_) = next().await else {
        panic!("expected Reconnected")
    };
    let DbEvent::Tables(Ok(_)) = next().await else {
        panic!("tables after reconnect")
    };

    // A pooled dashboard session killed while idle is replaced transparently.
    handle.send(query(1, "SELECT pg_backend_pid()"));
    let pid = match next().await {
        DbEvent::QueryFinished {
            result: Ok(out), ..
        } => out.rows[0][0].text.clone().unwrap(),
        other => panic!("unexpected {other:?}"),
    };
    handle.send(script(&format!("SELECT pg_terminate_backend({pid})")));
    let DbEvent::ScriptFinished { result: Ok(_), .. } = next().await else {
        panic!("terminate failed")
    };
    handle.send(query(2, "SELECT pg_backend_pid()"));
    match next().await {
        DbEvent::QueryFinished {
            result: Ok(out), ..
        } => {
            assert_ne!(out.rows[0][0].text.as_deref(), Some(pid.as_str()))
        }
        other => panic!("unexpected {other:?}"),
    }

    // Auto-reconnect off: a closed session is a disconnect, as before.
    handle.set_auto_reconnect(false);
    handle.send(script("SET idle_session_timeout = '300ms'"));
    let DbEvent::ScriptFinished { result: Ok(_), .. } = next().await else {
        panic!("SET failed")
    };
    match next().await {
        DbEvent::Disconnected(Some(reason)) => assert!(reason.contains("57P05"), "{reason}"),
        other => panic!("unexpected {other:?}"),
    }
    handle.send(DbCommand::ListTables);
    let DbEvent::Disconnected(Some(_)) = next().await else {
        panic!("expected disconnect")
    };
    let DbEvent::Tables(Err(_)) = next().await else {
        panic!("tables must fail")
    };
}
