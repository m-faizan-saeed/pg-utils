# pg-column-reorder: PG Workbench

A desktop PostgreSQL workbench written in Rust with egui. It opens tools and
saved queries as tabs, and every tab shares one connection bar and one sidebar.

- **Column Reorderer** (tool tab): drag and drop a table's columns into a new
  order, then generate a **single-transaction migration script**. The script
  rebuilds the table in that order and keeps its data, constraints, indexes,
  sequences, triggers, rules, row-level security policies, grants, comments,
  publication membership and dependent views.
- **Query Dashboards** (query tabs): parameterized saved queries with a typed
  parameter form, a read-only guard, and a fast sortable results grid that can
  export to CSV, JSON and Markdown. You can open as many as you like.

PostgreSQL can't reorder columns in place. The script creates a copy of the table
with the new column order, copies the rows, swaps the tables, and then restores
everything that was attached to the old one.

## Workbench

- **Tabs**: each tab shows its icon and a badge, `Tool` or `Query`. A spinner
  appears while the tab is working, and `•` marks unsaved changes. Close a tab
  with `×` or a middle-click; if it has unsaved edits, you are asked first. **+** opens a tool,
  a saved query, or a new blank query. The Column Reorderer is a single tab, and
  you can open any number of query tabs. The open tabs are restored at the next
  start.
- **Shared connection**: the connection bar, the Connections list and the table
  explorer serve every tab. When you connect, disconnect or switch databases,
  every tab is told. Query tabs run on their own pooled sessions, so a long
  dashboard query doesn't block the reorderer, and the reverse holds too.
- **Tools & Saved Queries** (sidebar): launches the tools and lists the saved
  queries grouped by folder. Click a query to open it, or to focus it if it is
  already open. Right-click a query for *Open in new tab*, *Duplicate*,
  *Rename…* or *Delete…*. Right-click a table in the explorer for *Open in
  Column Reorderer* or *New query from this table*.

## Features (Column Reorderer)

- **Connection bar**: host, port, database, user, password, SSL mode
  (`Disable`, `Prefer`, `Require`, `Verify Full`). The fields are prefilled from
  `PGHOST`, `PGPORT`, `PGDATABASE`, `PGUSER`, `PGPASSWORD` and `PGSSLMODE`.
  Settings are remembered between runs, except the password.
- **Saved connections**: save any number of named connections to a TOML file and
  switch databases with one click in the **Connections** list. Right-click an
  entry to Edit, Duplicate or Delete it. See [Saved connections](#saved-connections).
- **Table explorer**: schemas and base tables from `information_schema.tables`,
  with a search filter.
- **Column reorderer**: drag a row by its body (anywhere left of its buttons),
  or use the move-up, move-down, move-to-top and move-to-bottom buttons. Each row shows the original and new
  position, the full type (`format_type`), and badges for `PK`, `FK`, `UNIQUE`,
  `NOT NULL`, `IDENTITY`, `DEFAULT` and `GENERATED`. Hover a badge to see the
  constraint or expression behind it.
- **Reset Order** and **Auto-Optimize Alignment**: Auto-Optimize sorts
  fixed-width columns from 8-byte to 1-byte alignment, followed by
  variable-length columns. It shows the estimated per-row padding before and
  after, using `pg_stats.avg_width` when the table has been analyzed.
- **Safety checks**: lock and size warnings based on `reltuples` and on-disk
  size, dependent views, foreign keys from other tables, publications, and
  objects that would block `DROP TABLE` (for example `BEGIN ATOMIC` SQL functions,
  or functions using the table's row type). Execution is blocked while any
  DANGER item is present.
- **Export and run**: copy to the clipboard, save a `.sql` file, **Dry Run**
  (runs the whole script and ends in `ROLLBACK`, then shows the exact Postgres
  error with its SQLSTATE and the failing script line), and **Execute**. Execute
  opens a confirmation dialog: you must confirm you have a backup and type the
  table name. A running statement can be cancelled.
- **Theme**: Light, Dark or System (follows the OS setting), chosen in the
  status bar and remembered between runs.

## Query Dashboards

A dashboard tab is a saved query plus a form for its parameters. Click
**✏ Edit SQL** to open the editor drawer. It has the name, folder and
description, a syntax-highlighted SQL editor, and a live template status that
shows each placeholder and its `$N`. **Save** (Ctrl+S) writes the query,
**Save as new…** makes a copy, and **Revert** discards your edits.

### Placeholders

Write named placeholders in double braces:

```sql
SELECT o.id, o.created_at, o.total, o.note
FROM shop.orders o
WHERE o.total >= {{min_total:numeric=400|Minimum total}}
  AND o.paid = {{paid:bool=false}}
  AND o.note ILIKE '%' || {{note_contains:text}} || '%'
  AND o.created_at >= {{since:date}}
LIMIT {{limit_rows:int=500}}
```

The syntax is `{{name}}`, `{{name:type}}`, `{{name:type=default}}` or
`{{name:type=default|Form label}}`, and a placeholder must close on the same line.
Names are identifiers (`[A-Za-z_][A-Za-z0-9_]*`).

| Type | Aliases | Sent as | Input | Empty input |
|---|---|---|---|---|
| `text` (default) | `string`, `varchar` | `text` | text field | `''` (empty string) |
| `int` | `integer`, `int4`, `int8`, `bigint` | `int8` | validated field | `NULL` |
| `numeric` | `decimal` | `numeric` (exact) | validated field | `NULL` |
| `float` | `float8`, `double` | `float8` | validated field | `NULL` |
| `bool` | `boolean` | `bool` | checkbox | always a value |
| `date` | | `date` (`YYYY-MM-DD`) | text field | `NULL` |
| `uuid` | | `uuid` | text field | `NULL` |

How the compiler (`src/query/template.rs`) handles placeholders:

- **It turns them into real bind parameters** (`$1 … $N`). Values are never put
  into the SQL text, so a value like `'); DROP TABLE x; --` is just a string.
- **A name used twice gets the same `$N`.** Conflicting types or defaults for one
  name are reported as errors.
- **It skips comments, strings and quoted text.** Placeholder-looking text inside
  `-- comments`, nested `/* comments */`, `'strings'` (including `E'…'`),
  `"identifiers"` and `$tag$ dollar quotes $tag$` is left alone.
- **It rejects positional parameters** (`$1`) written by hand, and reports the
  error with its line and column.
- **It checks defaults** against their type when the query is compiled.

Because empty numeric, date and uuid fields mean `NULL`, you can write optional
filters such as `({{since:date}} IS NULL OR created_at >= {{since:date}})`.

### Running

- **Run**: the ▶ button or Ctrl+Enter. It is enabled only when every field is
  valid, and invalid fields are outlined in red. **Cancel** sends a
  server-side cancel. **Reset defaults** refills the form.
- **Read-only guard** (on by default): the query runs inside
  `BEGIN READ ONLY … COMMIT`, so `INSERT`, `UPDATE`, `DELETE` and DDL on regular
  tables fail with SQLSTATE 25006. PostgreSQL still allows writes to
  *temporary* tables in a read-only transaction. Turn the guard off to run
  writes, which then commit. A saved query stores its own default for the guard.
- **Row limit**: *Max rows* (default 10 000, up to 500 000) is applied on the
  server through a portal, so a huge result is never fully transferred. When the
  result is cut off, the footer says so.

### Results grid

- **Large results stay fast.** Rows are virtualized, so 500 000 rows scroll
  smoothly. The header is sticky, and columns are resizable.
- **Click a header** to sort ascending, then descending, then back to the
  original order. Sorting is numeric for numbers, and NULLs always sort last.
- **The quick filter** searches every column, ignoring case.
- **NULL** is shown as a dimmed italic badge. Numbers are right-aligned in a
  monospace font. Booleans show as ✔/✖, and newlines as `↵`.
- **Click a cell** to copy it, with a toast to confirm. **Double-click a row** to
  open the row inspector. The inspector has previous and next buttons, shows
  every column with JSON pretty-printed, and has *Copy row as JSON*.
- **Every PostgreSQL type is shown.** Decoding is generic and never panics. It
  covers integers, `numeric` (exactly, with any number of digits), floats,
  `money`, text types, `json`/`jsonb`/`jsonpath`, date/time types, `interval`,
  `uuid`, network types, bit strings, geometric types, `pg_lsn`, `tid`, arrays,
  ranges, multiranges, records, enums and domains. Anything else is shown as
  `\x` hex. `timestamptz` values are shown in the session's `TimeZone`, the
  same way psql shows them.
- **The footer** shows the rows returned (or rows affected), the server time in
  ms, and whether the guard was on. *Copy as Markdown*, *Copy as CSV*,
  *Export CSV…* and *Export JSON…* use the rows currently visible, after
  filtering and sorting. CSV follows RFC 4180 and writes NULL as an empty field.
  JSON numbers are written as numbers only when they are exact, and JSON
  columns are embedded as JSON.

### Saved queries file

Saved queries live in `queries.toml`, next to `connections.toml` (see the table
below). You can override the location with `--queries FILE` or
`PG_REORDER_QUERIES`. Writes are atomic, and a file that doesn't parse is never
overwritten.

```toml
[[query]]
name = "Big orders"
folder = "Sales"                 # optional; groups the sidebar
description = "Orders at or above a minimum total"
read_only = true                 # default true
sql = """
SELECT * FROM shop.orders WHERE total >= {{min_total:numeric=400}}"""
```

## What the generated script does

| Step | Action |
|---|---|
| 1 | `BEGIN` |
| 2 | `LOCK TABLE … IN ACCESS EXCLUSIVE MODE` |
| 3 | Drop dependent views and materialized views, deepest dependents first (never `CASCADE`) |
| 4 | `CREATE TABLE <t>__reorder_new` in the new column order, with defaults, identity, generated columns, collations, compression, `UNLOGGED`, storage parameters and tablespace. PK/UNIQUE/CHECK/EXCLUDE and outgoing FKs are created inline. Index-backed constraints get temporary names, because their indexes share the schema namespace with the old table's. Then set the owner and the per-column storage and statistics settings. |
| 5 | `INSERT … SELECT` with `OVERRIDING SYSTEM VALUE` when needed. Generated columns are recomputed. An optional row-count check aborts on any mismatch. `NOT VALID` constraints are re-added *after* the copy so legacy rows don't fail. Identity sequence positions are carried over, and serial sequences are re-owned so they survive the drop. |
| 6 | Drop the foreign keys on other tables that reference this table |
| 7 | `DROP TABLE <t> RESTRICT` |
| 8 | Rename `<t>__reorder_new` to `<t>` |
| 9 | Restore the original constraint and identity-sequence names |
| 10 | Recreate secondary indexes, `CLUSTER ON`, `REPLICA IDENTITY` and extended statistics |
| 11 | Recreate incoming and self-referencing foreign keys |
| 12 | Recreate triggers (with their enabled/disabled state), rules, RLS policies, and `ENABLE`/`FORCE ROW LEVEL SECURITY` |
| 13 | Sync owned sequences with `setval()`. This only ever moves a sequence forward. |
| 14 | Reapply table and column `GRANT`s, comments, and publication membership (including column lists and row filters) |
| 15 | Recreate dependent views and materialized views, with their owners, grants, comments, indexes and triggers |
| 16 | `COMMIT` (or `ROLLBACK` for a dry run) |

All definitions come from `pg_get_*def()`, read inside a `REPEATABLE READ` snapshot
with an empty `search_path`. Every name is therefore schema-qualified, and the script
behaves the same whatever `search_path` it later runs under. The output is
deterministic: the same input always produces the same script.

## Building

Requirements: Rust 1.88 or newer (`rustup`). The crate has **no OpenSSL or
native-tls dependency**. TLS uses `rustls` with the `ring` backend and the
Mozilla root store from `webpki-roots`, and Linux needs no GTK. The release profile
uses `lto = true`, `codegen-units = 1` and `strip = true`.

### Linux desktop build (recommended)

```bash
cargo build --release
ldd target/release/pg-column-reorder
#   libc.so.6, libm.so.6, libgcc_s.so.1   <- the only linked libraries
```

The only linked libraries are glibc and libgcc_s. OpenGL/EGL, X11/xkbcommon and
Wayland are loaded with `dlopen()` at runtime from the desktop that runs the app.
To get one binary that runs on any distribution with glibc 2.28 or newer, build
against an old glibc with [cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild):

```bash
cargo install cargo-zigbuild    # also needs `zig` installed
cargo zigbuild --release --target x86_64-unknown-linux-gnu.2.28
```

### Linux fully static build (musl): headless only

```bash
rustup target add x86_64-unknown-linux-musl
# `ring` compiles a little C/asm; clang works if musl-gcc isn't installed:
CC_x86_64_unknown_linux_musl=clang \
  cargo build --release --target x86_64-unknown-linux-musl
file target/x86_64-unknown-linux-musl/release/pg-column-reorder   # static-pie linked
```

This produces a fully static executable, but **it cannot open a window**. A static
musl binary has no `dlopen()`, so winit and glutin can't load the system's
Wayland, X11 or GL libraries (`Dynamic loading not supported`). Use the glibc
build above for desktops. `.cargo/config.toml` sets `+crt-static` for the musl
targets.

### Windows (static C runtime)

`.cargo/config.toml` enables `-C target-feature=+crt-static` for
`x86_64-pc-windows-msvc`, so the `.exe` doesn't need the Visual C++
Redistributable. Release builds use the Windows GUI subsystem, so no console window
appears.

On Windows (Visual Studio Build Tools installed):

```powershell
rustup target add x86_64-pc-windows-msvc
cargo build --release --target x86_64-pc-windows-msvc
dumpbin /dependents target\x86_64-pc-windows-msvc\release\pg-column-reorder.exe
#   only system DLLs (KERNEL32, USER32, GDI32, OPENGL32, ...); no VCRUNTIME140.dll
```

Cross-compiling from Linux with [cargo-xwin](https://github.com/rust-cross/cargo-xwin),
which downloads the MSVC CRT and Windows SDK:

```bash
cargo install cargo-xwin
rustup target add x86_64-pc-windows-msvc
cargo xwin build --release --target x86_64-pc-windows-msvc
```

## Usage

```bash
pg-column-reorder                                  # pick a saved connection or fill in the bar
pg-column-reorder --connection "Staging"           # connect with a saved connection
pg-column-reorder --connection "Staging" --table sales.orders
PGHOST=db PGUSER=me pg-column-reorder --connect    # libpq environment variables
pg-column-reorder --connections ./team-connections.toml
pg-column-reorder --connection "Staging" --query "Big orders"   # open a dashboard
pg-column-reorder --queries ./team-queries.toml
```

### Saved connections

Fill in the connection bar, give it a name, and click **💾 Save**. When an entry is
loaded, the button reads **Update** and changes that entry, including a rename.
Clicking an entry in the **Connections** list connects to it, replacing the
current session. **+ New** clears the bar for a new entry.

The connections are stored in a TOML file:

| Platform | Default location |
|---|---|
| Linux | `$XDG_CONFIG_HOME/pg-column-reorder/connections.toml` (usually `~/.config/…`) |
| macOS | `~/Library/Application Support/pg-column-reorder/connections.toml` |
| Windows | `%APPDATA%\pg-column-reorder\connections.toml` |

You can override the location with `--connections FILE` or `PG_REORDER_CONNECTIONS`.
The file is plain TOML that you can edit by hand or share with your team:

```toml
[[connection]]
name = "Staging"
host = "staging.internal"
port = 6432            # optional, default 5432
database = "app"
user = "deploy"
ssl_mode = "require"   # disable | prefer | require | verify-full (default prefer)
# password = "…"       # only present if "Save password" was ticked
```

The rules:

- **Names are unique**, ignoring case.
- **Each database is saved once**: the same host, port, database and user can't
  be saved twice under different names.
- **Passwords are optional.** They are written only when **Save password** is
  ticked, and they are stored in plain text. On Unix the file is created with
  permissions `0600` in a `0700` directory. Without a saved password, type it into
  the bar and press Enter.
- **Writes are atomic** (temporary file, then rename).
- **A broken file is never overwritten.** If the file doesn't parse, the error is
  shown and saving is disabled until you fix or move the file. Hand-edited entries
  with duplicate names are skipped, with a warning.

Startup precedence for the connection bar: the last used state, then the last
used saved connection, then the `PG*` environment variables, then
`--connection NAME`.

**Auto-reconnect** (a checkbox in the connection bar, on by default, remembered
between runs): many servers close idle sessions, for example with
`idle_session_timeout` (`FATAL … 57P05`), a pooler, or an admin script. With
auto-reconnect on, this no longer disconnects you:

- **The app stays connected.** The status dot turns amber, and the label reads
  "idle, reopens on use". Hover it to see the server's message.
- **The session reopens on next use.** When the app next needs the database, it
  opens a new session with the same settings, trying up to three times over
  about 4 seconds. The app does not reconnect immediately, so it does not keep
  an idle session open against the server's policy.
- **Introspection is retried once** if the session closed under it. Migration
  scripts and dry runs are never repeated; if a session dies mid-script, the
  error is shown.
- **Dashboard sessions** closed while idle in the pool are replaced. A
  read-only query that failed because its pooled session had just been closed
  is run once more on a new session.
- **If reopening fails**, the app disconnects and shows the error. With
  auto-reconnect off, a closed session disconnects immediately, as before.

SSL modes: `Prefer` and `Require` encrypt the connection but, **like libpq**, do
not verify the server certificate. `Verify Full` verifies the chain and host name
against public CAs (webpki-roots). Custom CA files are not supported yet.

## Tests

```bash
cargo test     # unit tests: generator, quoting, template compiler, decoding, exports, ...

# End-to-end against a real server (needs a superuser; creates and drops the
# schemas rt / rt_deps, the role rt_reader and the table public.dashboard_rw_test,
# so use a throwaway database):
PG_REORDER_TEST_DSN="host=localhost port=5432 user=postgres dbname=postgres" \
  cargo test -- --test-threads=1
```

`tests/live_query.rs` checks the dashboard engine against a real server:

- Generic decoding of about 60 types must match the server's own text output,
  including `timestamptz` in three time zones.
- Typed parameters must round-trip, including an SQL-injection string passed as a
  value.
- The read-only guard must block writes, and the row limit must hold.
- The worker must run queries concurrently and cancel them.
- Sessions closed by `idle_session_timeout` or `pg_terminate_backend` must be
  reopened, and a closed session must still disconnect when auto-reconnect is off.

`tests/live_pg.rs` covers the migration generator:

It builds a deliberately awkward table: a quoted reserved-word name,
identity `ALWAYS` with a custom start and increment, `serial`, a stored generated
column, `COLLATE`, an enum, an array, `EXCLUDE`, a self-referencing FK, a
`NOT VALID` check, an incoming FK, partial and expression indexes, extended
statistics, triggers (one disabled), a rule, RLS with `FORCE` and policies, table
and column grants, comments, a publication with a column list and row filter, a
view on a view, and a materialized view with an index. It then:

- runs a dry run and checks that nothing changed;
- migrates with the column order reversed;
- checks that a full catalog fingerprint and a data checksum are identical before
  and after, and that dropped columns were reclaimed;
- checks that sequences continue without reusing ids and that every constraint is
  still enforced;
- migrates a second time from freshly introspected metadata.

## Limitations

- Partitioned tables, partitions, tables in an inheritance hierarchy, and typed
  tables are refused.
- The table is locked (`ACCESS EXCLUSIVE`) for the whole copy and index rebuild.
  Plan a maintenance window for large tables. A dry run does the same work and
  takes the same locks while it runs.
- Grants are re-issued by the role that runs the script. The original grantor is
  not preserved. `ALTER DEFAULT PRIVILEGES` of that role may add grants to the new
  table.
- Grants on identity sequences, security labels, per-column statistics targets on
  expression indexes, and view column defaults are not recreated.
- Objects reported as DANGER (for example `BEGIN ATOMIC` functions referencing
  the table) must be dropped and recreated manually around the migration.

## Project layout

```
src/main.rs              entry point: Tokio runtime + eframe window
src/storage/mod.rs       config-dir lookup, atomic private file writes
src/storage/queries.rs   saved queries (TOML store)
src/config.rs            saved connections (TOML store)
src/model/schema.rs      TableMetadata, ColumnInfo, ConstraintInfo, IndexInfo, ViewDependency, ...
src/db/mod.rs            connection (rustls), background worker, query session pool, errors
src/db/introspect.rs     pg_catalog queries
src/sql/generator.rs     migration script builder + unit tests
src/sql/ident.rs         identifier / literal quoting
src/sql/warnings.rs      safety analysis
src/sql/alignment.rs     tuple padding estimate and optimizer
src/query/template.rs    {{placeholder}} compiler -> $1..$N, typed parameter values
src/query/executor.rs    read-only transaction, typed binds, portal row limit
src/query/decode.rs      generic binary decoding of any PostgreSQL type
src/query/export.rs      CSV / Markdown / JSON
src/ui/app.rs            WorkbenchApp shell: connection bar, sidebar, tab strip, dialogs
src/ui/tabs/mod.rs       ToolTab trait, ToolKind registry, shared AppContext
src/ui/tabs/column_reorder.rs  Column Reorderer tab
src/ui/tabs/query_dashboard.rs Query Dashboard tab (editor, parameters, run bar, footer)
src/ui/tabs/result_grid.rs     virtualized results table and row inspector
src/ui/toast.rs          toast notifications
src/ui/reorder.rs        drag-and-drop column list
src/ui/highlight.rs      SQL syntax highlighting
src/ui/devtools.rs       debug-build-only screenshot automation
tests/live_pg.rs         end-to-end migration tests against PostgreSQL
tests/live_query.rs      end-to-end dashboard / decoding tests against PostgreSQL
```
