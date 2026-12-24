# pg-workbench: PG Workbench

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
- **Cascade Delete / Purge** (tool tab): delete rows *together with every row
  that depends on them* through foreign keys. It previews the whole dependency
  tree with row counts in a read-only transaction, lets you review and untick
  rows, detach nullable foreign keys instead of deleting, back up the affected
  rows, dry run, and then purge in one transaction.
- **Key / Value Remapper** (tool tab): change the values of a primary key or
  single-column UNIQUE key that foreign keys point at (renumber ids, swap two
  keys, rename codes). Every referencing column is updated in the same
  transaction, collision-free, the foreign keys are restored from their exact
  definitions, and the owned sequence is resynced.

PostgreSQL can't reorder columns in place. The script creates a copy of the table
with the new column order, copies the rows, swaps the tables, and then restores
everything that was attached to the old one.

## Workbench

- **Tabs**: each tab shows its icon and a badge, `Tool` or `Query`. A spinner
  appears while the tab is working, and `•` marks unsaved changes. Close a tab
  with `×`, a middle-click or Ctrl+W; right-click a tab for *Close*, *Close
  others*, *Close tabs to the right* and *Close all*. Tabs with unsaved edits
  ask first, one at a time. A tab running a migration, a purge or a remap stays open until
  that finishes. **+** opens a tool,
  a saved query, or a new blank query. The Column Reorderer is a single tab; you
  can open any number of query tabs, Cascade Delete tabs and Key Remapper tabs. The open tabs are restored at the next
  start.
- **Shared connection**: the connection bar, the Connections list and the table
  explorer serve every tab. When you connect, disconnect or switch databases,
  every tab is told. Query tabs run on their own pooled sessions, so a long
  dashboard query doesn't block the reorderer, and the reverse holds too.
- **Table explorer** (sidebar): clicking a table sends it to the active tab
  when that tab works on one table: the Column Reorderer loads it, and a Cascade
  Delete tab makes it the root table, and a Key Remapper tab loads its key. The line above the list names the tab
  that receives the click, and the tab's current table is highlighted. When
  the active tab is a query (or no tab is open), a click opens the table in the
  Column Reorderer. While a migration, scan, purge or remap is running, the tab's table
  is locked and the click is refused.
- **Tools & Saved Queries** (sidebar): launches the tools and lists the saved
  queries grouped by folder. Click a query to open it, or to focus it if it is
  already open. Right-click a query for *Open in new tab*, *Duplicate*,
  *Rename…* or *Delete…*. Right-click a table in the explorer for *Open in
  Column Reorderer*, *New query from this table*, *Cascade delete / purge
  rows…* or *Open in Key Remapper*.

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

## Cascade Delete / Purge

Deleting a row that other tables reference usually fails (`RESTRICT` /
`NO ACTION`) or silently removes far more than expected (`ON DELETE CASCADE`).
This tool shows the full impact first and deletes in a safe, explicit order.

1. **Select**: click the root table in the sidebar's table explorer while the
   tab is active (or use the searchable picker, or right-click a table and choose
   *Cascade delete / purge rows…* for a new tab), type a `WHERE` condition and a row limit (default 1000), then
   **Scan & Preview** (Ctrl+Enter). An empty `WHERE` is refused unless *Allow
   unfiltered* is ticked. A `;` outside strings and comments, unbalanced
   parentheses and unterminated strings are rejected.
2. **Scan** (read only, always rolled back): the incoming foreign keys are read
   recursively from `pg_catalog` (column mapping, `ON DELETE` rule,
   nullability, deferrability, whether an index supports the lookup), with each
   table's primary key (or a unique `NOT NULL` index, or `ctid` as a last resort)
   and its triggers. The affected rows are collected into temporary staging
   tables: one per table, deduplicated, `WITH RECURSIVE` for self-references,
   a fixed-point loop for cycles between tables. The `WHERE` condition runs
   only here, after the transaction has been switched to `READ ONLY`.
3. **Review**:
   - *Dependency tree* with row counts and badges (`ROOT`, `RESTRICT`,
     `DB CASCADE`, `DB SET NULL`, `SELF-REF`, `CYCLE`, `SHARED`,
     `UNINDEXED FK`, `TRIGGERS`); hover for the constraint and its columns.
     For a nullable foreign key, choose *Delete rows* or *Set FK to NULL
     (Detach)*.
   - *Deletion order*: the numbered statements, with `UPDATE` and `DEFER` steps
     marked.
   - The data inspector pages through any table's affected rows (250 or 500 a
     page) with the foreign-key columns highlighted. On the root table, untick
     rows to keep them. It has filter, sort, click-to-copy, a row inspector and
     CSV / JSON export.
   - After changing choices or ticks, **Recalculate Impact** recounts.
4. **Act**:
   - The *Safety* panel lists blockers (a foreign-key cycle that can't be
     broken), large deletions (threshold adjustable, default 1000 rows),
     unindexed foreign keys, triggers, tables without a primary key, row-level
     security, and a reminder that soft references (ids stored without a
     constraint) are not detected.
   - *Copy SQL* / *Save .sql*, a full backup of every affected row (one JSON
     document, one CSV file per table, or a restore script, below), and a *Dry
     Run* that executes the exact script and rolls it back. The dry run reports,
     for every statement, the previewed and the actual row count.
   - **Backup → Restore script (INSERT SQL)** saves a `.sql` file that undoes
     the purge in one transaction. It captures the rows as they are now (read
     only, like the preview). It `INSERT`s every row the purge deletes, parents
     before children (the reverse of the delete order), 100 rows per statement.
     Then it `UPDATE`s the rows the purge keeps but sets to `NULL` or `DEFAULT`
     (detached, or `ON DELETE SET NULL / SET DEFAULT`) back to their original
     foreign-key values. Details:
     - Values are written as quoted literals of their text form, captured in
       UTC with ISO dates, full float precision and hex `bytea`. PostgreSQL
       converts them to each column's type, so arrays, JSON, intervals,
       timestamps and binary data round-trip exactly.
     - Generated columns are left out (computed again). Identity columns keep
       their values (`OVERRIDING SYSTEM VALUE`).
     - Foreign-key cycles are undone the way the purge broke them. The
       cycle-break column is inserted as `NULL` and set once both tables are
       back. Deferrable constraints are deferred (`SET CONSTRAINTS ALL
       DEFERRED`).
     - A self-referencing table is inserted in a single statement, because
       PostgreSQL checks the foreign key at the end of the statement.
     - Rows of tables without a key are found again by comparing every column
       as text.
     - INSERT/UPDATE triggers fire. Rows that the purge's own triggers wrote
       (audit tables) are not removed. A row re-created meanwhile with the same
       key makes the whole restore roll back. A commented-out `SET LOCAL
       session_replication_role = replica` line skips triggers and foreign-key
       checks (superuser only).
   - **Execute Purge** asks you to confirm that you reviewed and backed up, and
     to type the root table's name. Execute is disabled while there are
     blockers, no rows are selected, or the counts are out of date. Once it has
     run, the preview is stale and can't be executed again.

The script is deterministic:
- The reviewed root rows are pinned by key with literal `VALUES` into
  `pg_temp._purge_0_<root>`, and the filter is not run again.
- Dependent rows are staged again inside the transaction, so rows added since
  the preview are included, and the dry run shows the new counts.
- Then come `SET CONSTRAINTS … DEFERRED` (only for deferrable foreign keys in a
  cycle), `UPDATE … SET NULL` for detaches, `ON DELETE SET NULL / SET DEFAULT`
  rules and cycle breaks, and one `DELETE … USING` per table, leaf to root.
- It is wrapped in `BEGIN` / `COMMIT`, and the staging tables are `ON COMMIT
  DROP`.
- The tool never uses `TRUNCATE … CASCADE` or `session_replication_role`, so
  triggers and constraints stay in force.

## Key / Value Remapper

Changing a primary key that other tables reference usually means dropping
constraints by hand, updating every child in the right order and hoping no
two new values collide halfway. This tool does it in one checked transaction.

1. **Select**: click a table in the sidebar while the tab is active (or
   right-click a table and choose *Open in Key Remapper*). The eligible columns
   are the ones that a valid, single-column, non-partial `PRIMARY KEY` or
   `UNIQUE` index covers. The primary key is selected first; pick another one in
   the *Column* box. Supported types: `smallint`, `integer`, `bigint`, `text` /
   `varchar(n)` (and domains over them), and `uuid`.
2. **Discovery** (read only, one `REPEATABLE READ` snapshot): every foreign key
   that references the column, found in `pg_catalog`. That includes
   self-references, composite foreign keys that contain the column, and
   references to a referencing column that is itself unique (a "key of a
   key", followed transitively). For each one the tool reads the exact
   definition (`pg_get_constraintdef`), its `ON UPDATE` / `ON DELETE` rules, and
   whether the child column is unique, has `CHECK`s or `UPDATE` triggers. It also
   reads the identity kind (`ALWAYS` / `BY DEFAULT`), the owned sequence
   (`pg_get_serial_sequence`), and the number of references to each value.
3. **Map**: the editor lists every row with its position (`#`), its current
   value, an editable new value, up to three context columns (`name`, `code`,
   `title`, …) and the number of references (hover for the count per child
   column).
   - **WHERE** (optional): a condition on the table, as in the purge tool,
     such as `id >= 4 AND tenant = 1`. It is checked the same way (no `;`,
     balanced parentheses, closed strings and comments) and runs read only on
     the server, with your `search_path`. Only the matching rows are listed,
     and the helpers never change a row outside the filter. Apply or clear it
     at any time; your edits are kept. *Show rows outside WHERE* lists the other
     rows too, dimmed. Every row still counts for the duplicate checks, and an
     invalid row hidden by a filter is announced above the table.
   - *Renumber* (start / step, default 1 / 1) and *Shift by* an offset change
     the rows under **Apply to**: all shown rows (after the WHERE filter, the
     text filter and *Show changed only*), or a range `#from` to `#to` of them.
     Right-click a row's `#` to apply the helpers from that row on, up to it,
     or to it only. For example, to make room for a new id 4, choose rows #4 to
     the end and *Shift by* 1. The overlapping update is collision-free, like
     any other remap.
   - *Reset all* (every row) and *Show changed only*.
   - Validation runs as you type. It flags values that don't parse for the
     column type or don't fit, empty values, and duplicates, including a new
     value that collides with a row you didn't change. Invalid rows turn red
     with the reason; changed rows are highlighted.
4. **Review**: the *Impact* panel lists every referencing column with the rows
   it will update and badges (`TARGET`, `SELF-REF`, `CHILD UNIQUE`, `INDIRECT`,
   `ON UPDATE CASCADE`, `TRIGGERS`). The *Safety* panel warns about `UPDATE`
   triggers that will fire, identity `ALWAYS`, unique child columns, `CHECK`
   constraints that the temporary values might break, row-level security, the
   locks taken, the sequence resync, and soft references (ids stored without a
   foreign key, which are not updated).
5. **Act**: *Copy SQL*, *Save .sql…*, *Dry Run* (runs the exact script and
   rolls it back, then shows the expected and actual row count of every
   statement, or the PostgreSQL error and the statement that raised it), and
   **Execute Remap…**. Execute asks for confirmation with a summary first, and
   the tab reloads afterwards. Under *Temporary values* you can choose whether the
   values used mid-swap are below the smallest value in use (negative, the
   default) or above the largest. *Above* is the default when a remapped column
   has a `CHECK` constraint such as `id > 0`.

### The remap script

| Step | Action |
|---|---|
| 1 | `BEGIN`, `SET LOCAL lock_timeout = '10s'` |
| 2 | One `LOCK TABLE … IN ACCESS EXCLUSIVE MODE` for the target and every referencing table |
| 3 | `CREATE TEMP TABLE _key_remap (old_val, tmp_val, new_val) ON COMMIT DROP`, filled in batches of 1000 rows |
| 4 | A guard `DO` block aborts if any temporary value is already in use (for example rows added after the script was generated) |
| 5 | Drop the incoming foreign keys |
| 6 | Identity `ALWAYS` columns become `BY DEFAULT` |
| 7 | Update the key and every unique child column in two phases (`old → tmp`, then `tmp → new`), so no unique index ever sees a collision, even for overlapping renumbers (3→1, 4→2, 5→3) or swaps (1↔2). Non-unique child columns are updated directly (`old → new`) |
| 8 | Restore identity `ALWAYS` |
| 9 | Re-add every foreign key with its original name and exact definition (`DEFERRABLE`, `NOT VALID`, `ON UPDATE` / `ON DELETE` included) |
| 10 | `setval(pg_get_serial_sequence(…), max(key))` so new rows continue after the highest value (optional) |
| 11 | `COMMIT` |

Every update joins on `pg_temp._key_remap`. The script never touches
`session_replication_role`, so triggers fire and constraints are rechecked
when the foreign keys are re-added.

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
ldd target/release/pg-workbench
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
file target/x86_64-unknown-linux-musl/release/pg-workbench   # static-pie linked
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
dumpbin /dependents target\x86_64-pc-windows-msvc\release\pg-workbench.exe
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
pg-workbench                                  # pick a saved connection or fill in the bar
pg-workbench --connection "Staging"           # connect with a saved connection
pg-workbench --connection "Staging" --table sales.orders
PGHOST=db PGUSER=me pg-workbench --connect    # libpq environment variables
pg-workbench --connections ./team-connections.toml
pg-workbench --connection "Staging" --query "Big orders"   # open a dashboard
pg-workbench --queries ./team-queries.toml
```

### Saved connections

Fill in the connection bar, give it a name, and click **💾 Save**. When an entry is
loaded, the button reads **Update** and changes that entry, including a rename.
Clicking an entry in the **Connections** list connects to it, replacing the
current session. **+ New** clears the bar for a new entry.

The connections are stored in a TOML file:

| Platform | Default location |
|---|---|
| Linux | `$XDG_CONFIG_HOME/pg-workbench/connections.toml` (usually `~/.config/…`) |
| macOS | `~/Library/Application Support/pg-workbench/connections.toml` |
| Windows | `%APPDATA%\pg-workbench\connections.toml` |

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
# schemas rt / rt_deps / purge_t / remap_t, the role rt_reader and the table
# public.dashboard_rw_test, so use a throwaway database):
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

`tests/live_purge.rs` checks the cascade delete against a schema that contains:
- a `RESTRICT` chain and a diamond (one table reached through two foreign
  keys, one of them `ON DELETE CASCADE`);
- a composite foreign key, a table without a primary key (`ON DELETE SET NULL`,
  unindexed), a self-referencing tree, and a mixed-case name with a composite
  primary key;
- a two-table cycle and a `DELETE` trigger;
- a table with an identity column, a generated column and awkward values
  (`bytea`, floats, arrays, intervals, timestamps, JSON, quotes, backslashes,
  newlines, non-ASCII text).

The test checks that:
- the scan finds the exact rows and counts, changes nothing, and refuses writes
  hidden in the filter (`SELECT evil()` fails with a read-only error);
- a filter containing `;` is rejected;
- row pages, root-row selection and backups are correct;
- dry-run counts match the preview and change nothing;
- unticking rows and detaching a foreign key recalculate correctly;
- the real purge leaves exactly the expected rows, and running it again affects
  nothing;
- the restore script, captured before the purge and run after it, brings back
  every table's contents exactly (all rows and foreign keys; only the rows the
  delete trigger logged stay);
- a long scan can be cancelled.

`tests/live_remap.rs` checks the key remapper against a schema with an identity
`ALWAYS` key (custom start), a self-referencing foreign key, a `bigint` child
with `ON UPDATE CASCADE` and an `UPDATE` trigger, a unique child column that is
itself referenced (a key of a key), a `DEFERRABLE` and a composite `NOT VALID`
foreign key, a `varchar` `UNIQUE` code column referenced by another table, and a
`uuid` key. It checks that:
- discovery finds the right columns, depth, identity, trigger, sequence,
  foreign keys and reference counts;
- an overlapping renumber dry run reports the expected counts and changes
  nothing;
- a WHERE filter selects the right keys, with subqueries and comments; `;`,
  unknown columns and side effects (`nextval()` in a read-only transaction)
  are refused, and a broken filter doesn't break the load;
- shifting the rows matching `id >= 3` up by one opens a gap, and the
  referencing rows follow;
- the real remap leaves every row and foreign key consistent with the mapping and
  every constraint definition identical, with identity `ALWAYS` restored, the
  sequence continuing after the new maximum, and the trigger fired once per
  updated row;
- swapping two text codes and two uuids works;
- a stale script whose temporary values are now in use is stopped by the guard
  and changes nothing.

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

Cascade Delete:

- Only declared foreign keys are followed.
- A dependency graph of more than 400 tables is refused; start from a table
  further down.
- A scan takes at most 100,000 root rows; purge larger sets in batches.
- A cycle of `NOT NULL`, non-deferrable foreign keys between tables is a
  blocker. Make one of them deferrable or nullable, or delete in two passes.

Key / Value Remapper:

- Only declared foreign keys are followed; values stored without a constraint
  (soft references, JSON, other databases) are not updated.
- Only single-column keys of integer, text / varchar or uuid type are supported.
  A composite foreign key is updated only in the column that references the key.
- At most 100,000 rows can be loaded into the editor.
- Every table involved is locked `ACCESS EXCLUSIVE` while the script runs, and
  foreign keys are revalidated when re-added (a full scan of each child).

Column Reorderer:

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
src/sql/purge_generator.rs cascade-delete planner (staging, cycle breaks, delete order) and SQL
src/sql/purge_restore.rs  restore script for a purge (INSERTs in insert order, FK UPDATEs)
src/model/purge.rs       foreign-key graph, purge plan, impact and dry-run types
src/db/fk_graph.rs       FK graph introspection, read-only scan, row pages, backup, dry run / purge
src/sql/remap_generator.rs key remap validation, renumber / shift, temporary values, script and warnings
src/model/remap.rs       remap target, referencing columns and foreign keys
src/db/remap.rs          remap discovery (candidates, FK closure, references) and dry run / execute
src/query/template.rs    {{placeholder}} compiler -> $1..$N, typed parameter values
src/query/executor.rs    read-only transaction, typed binds, portal row limit
src/query/decode.rs      generic binary decoding of any PostgreSQL type
src/query/export.rs      CSV / Markdown / JSON
src/ui/app.rs            WorkbenchApp shell: connection bar, sidebar, tab strip, dialogs
src/ui/tabs/mod.rs       ToolTab trait, ToolKind registry, shared AppContext
src/ui/tabs/column_reorder.rs  Column Reorderer tab
src/ui/tabs/query_dashboard.rs Query Dashboard tab (editor, parameters, run bar, footer)
src/ui/tabs/cascade_delete.rs  Cascade Delete / Purge tab
src/ui/tabs/key_remap.rs Key / Value Remapper tab
src/ui/widgets/data_table.rs   virtualized results table and row inspector (shared)
src/ui/widgets/script_view.rs  read-only highlighted SQL script view (shared)
src/ui/toast.rs          toast notifications
src/ui/reorder.rs        drag-and-drop column list
src/ui/highlight.rs      SQL syntax highlighting
src/ui/devtools.rs       debug-build-only screenshot automation
tests/live_pg.rs         end-to-end migration tests against PostgreSQL
tests/live_query.rs      end-to-end dashboard / decoding tests against PostgreSQL
tests/live_purge.rs      end-to-end cascade delete tests against PostgreSQL
tests/live_remap.rs      end-to-end key remap tests against PostgreSQL
```
