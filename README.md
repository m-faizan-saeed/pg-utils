# pg-column-reorder

A desktop app (Rust, egui) that connects to PostgreSQL, lets you drag-and-drop a
table's columns into a new order, and generates a **single-transaction migration
script** that rebuilds the table in that order while preserving its data,
constraints, indexes, sequences, triggers, rules, row-level security policies,
grants, comments, publication membership and dependent views.

PostgreSQL can't reorder columns in place. The script creates a copy of the table
with the new column order, copies the rows, swaps the tables, and then restores
everything that was attached to the old one.

## Features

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

SSL modes: `Prefer` and `Require` encrypt the connection but, **like libpq**, do
not verify the server certificate. `Verify Full` verifies the chain and host name
against public CAs (webpki-roots). Custom CA files are not supported yet.

## Tests

```bash
cargo test                         # unit tests: generator order, quoting, edge cases, ...

# End-to-end against a real server (needs a superuser; creates and drops the
# schemas rt / rt_deps and the role rt_reader, so use a throwaway database):
PG_REORDER_TEST_DSN="host=localhost port=5432 user=postgres dbname=postgres" \
  cargo test --test live_pg -- --test-threads=1
```

The live test builds a deliberately awkward table: a quoted reserved-word name,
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
src/config.rs            saved connections (TOML store)
src/model/schema.rs      TableMetadata, ColumnInfo, ConstraintInfo, IndexInfo, ViewDependency, ...
src/db/mod.rs            connection (rustls), background worker, error formatting
src/db/introspect.rs     pg_catalog queries
src/sql/generator.rs     migration script builder + unit tests
src/sql/ident.rs         identifier / literal quoting
src/sql/warnings.rs      safety analysis
src/sql/alignment.rs     tuple padding estimate and optimizer
src/ui/app.rs            eframe::App: state, layout, dialogs
src/ui/reorder.rs        drag-and-drop column list
src/ui/highlight.rs      SQL syntax highlighting
src/ui/devtools.rs       debug-build-only screenshot automation
tests/live_pg.rs         end-to-end tests against PostgreSQL
```
