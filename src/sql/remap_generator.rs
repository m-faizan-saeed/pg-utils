//! Key / value remapper: validation of the mapping, the renumber / shift
//! helpers, collision-free temporary values and the deterministic,
//! collision-safe remap script.
//!
//! The script, in one transaction:
//! 1. `SET LOCAL lock_timeout`, then `LOCK TABLE` every table involved
//!    (`ACCESS EXCLUSIVE`, target first);
//! 2. stage the changed values in `pg_temp._key_remap (old_val, tmp_val,
//!    new_val)` and check that no temporary value is in use;
//! 3. drop every foreign key referencing a remapped column (including
//!    self-references and keys of keys);
//! 4. switch `GENERATED ALWAYS` identity columns to `BY DEFAULT`;
//! 5. update the target column in two phases (`old -> tmp`, `tmp -> new`),
//!    so overlapping renumbers (`3→1, 4→2, 5→3`) and swaps (`1↔2`) never
//!    collide; referencing columns that are themselves unique are updated in
//!    two phases too, the others in one statement (`old -> new`);
//! 6. restore `GENERATED ALWAYS`, recreate the foreign keys from their exact
//!    `pg_get_constraintdef` (PostgreSQL validates every reference), and
//!    resync the column's sequence.
//!
//! Each `UPDATE` matches rows by their value *before* the remap, and every
//! column is written exactly once per phase, so the order of the updates
//! does not matter while the foreign keys are dropped.

use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::hash::{BuildHasher, Hasher};

use super::ident::{dollar_quote_tag, quote_ident, quote_literal};
use crate::model::purge::{SafetyWarning, Severity};
use crate::model::remap::{Identity, ParentRow, RefAction, RemapTarget, ValueKind};

/// Rows per `INSERT` into the mapping table.
pub const STAGE_BATCH: usize = 1000;

/// Name of the temporary mapping table.
pub const MAP_TABLE: &str = "_key_remap";

/// `lock_timeout` set at the start of the script.
pub const LOCK_TIMEOUT: &str = "10s";

/// What a new value must look like: the target's kind, narrowed to every
/// referencing column (an `int8` key referenced by an `int4` column only
/// takes `int4` values; `varchar(n)` lengths take the shortest).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValueSpec {
    pub kind: ValueKind,
    pub range: Option<(i64, i64)>,
    pub max_len: Option<usize>,
}

impl ValueSpec {
    pub fn of(target: &RemapTarget) -> Self {
        let kind = target.target().kind;
        let mut range = kind.range();
        let mut max_len = None::<usize>;
        for c in &target.columns {
            if let (Some((lo, hi)), Some((clo, chi))) = (range, c.kind.range()) {
                range = Some((lo.max(clo), hi.min(chi)));
            }
            if let Some(l) = c.max_len {
                max_len = Some(max_len.map_or(l, |m| m.min(l)));
            }
        }
        Self {
            kind,
            range,
            max_len,
        }
    }

    /// The canonical text of `input` (what PostgreSQL would print), or why
    /// it is not a valid value.
    pub fn canonical(&self, input: &str) -> Result<String, String> {
        match self.kind {
            ValueKind::Int2 | ValueKind::Int4 | ValueKind::Int8 => {
                let t = input.trim();
                if t.is_empty() {
                    return Err("empty value".into());
                }
                let v: i64 = t
                    .strip_prefix('+')
                    .unwrap_or(t)
                    .parse()
                    .map_err(|_| format!("not an integer: {t:?}"))?;
                if let Some((lo, hi)) = self.range
                    && !(lo..=hi).contains(&v)
                {
                    return Err(format!("out of range ({lo} .. {hi})"));
                }
                Ok(v.to_string())
            }
            ValueKind::Text => {
                if input.is_empty() {
                    return Err("empty value".into());
                }
                if let Some(max) = self.max_len {
                    let n = input.chars().count();
                    if n > max {
                        return Err(format!("too long: {n} characters, at most {max}"));
                    }
                }
                Ok(input.to_owned())
            }
            ValueKind::Uuid => canonical_uuid(input).ok_or_else(|| {
                if input.trim().is_empty() {
                    "empty value".to_owned()
                } else {
                    format!("not a UUID: {:?}", input.trim())
                }
            }),
        }
    }
}

/// `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` in lower case, from the forms
/// PostgreSQL accepts (any case, optional braces and hyphens).
fn canonical_uuid(input: &str) -> Option<String> {
    let t = input.trim();
    let t = t
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(t);
    let hex: String = t.chars().filter(|&c| c != '-').collect();
    if hex.len() != 32 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let h = hex.to_ascii_lowercase();
    Some(format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    ))
}

// ---- validation ------------------------------------------------------------------

/// The state of one row of the mapping editor.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RowCheck {
    /// Canonical new value (`None` for rows whose key is `NULL`).
    pub new: Option<String>,
    pub changed: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Validation {
    pub rows: Vec<RowCheck>,
    pub changed: usize,
    pub errors: usize,
}

impl Validation {
    pub fn ok(&self) -> bool {
        self.errors == 0
    }
}

/// Check every row's new value (`inputs[i]` for `rows[i]`): it must parse
/// for the column's type, be non-empty, and be unique across all rows,
/// including the rows that keep their value.
pub fn validate(spec: &ValueSpec, rows: &[ParentRow], inputs: &[String]) -> Validation {
    let mut out = Validation {
        rows: vec![RowCheck::default(); rows.len()],
        ..Default::default()
    };
    let mut owners: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, row) in rows.iter().enumerate() {
        let Some(current) = &row.value else {
            continue;
        };
        let input = inputs.get(i).map_or(current.as_str(), String::as_str);
        match spec.canonical(input) {
            Ok(new) => {
                out.rows[i].changed = &new != current;
                owners.entry(new.clone()).or_default().push(i);
                out.rows[i].new = Some(new);
            }
            Err(e) => {
                out.rows[i].changed = input != current;
                out.rows[i].error = Some(e);
            }
        }
    }
    for group in owners.values().filter(|g| g.len() > 1) {
        for &i in group {
            let other = group.iter().find(|&&o| o != i).copied().unwrap_or(i);
            let other_value = rows[other].value.as_deref().unwrap_or("NULL");
            let msg = if out.rows[other].changed {
                format!("duplicate: row {other_value} is also changed to this value")
            } else {
                format!("duplicate: row {other_value} already has this value")
            };
            out.rows[i].error.get_or_insert(msg);
        }
    }
    out.changed = out.rows.iter().filter(|r| r.changed).count();
    out.errors = out.rows.iter().filter(|r| r.error.is_some()).count();
    out
}

/// The changed rows as `(old, new)`, in row order. Only meaningful for a
/// validation without errors.
pub fn mapping(rows: &[ParentRow], validation: &Validation) -> Vec<(String, String)> {
    rows.iter()
        .zip(&validation.rows)
        .filter(|(_, c)| c.changed && c.error.is_none())
        .filter_map(|(r, c)| Some((r.value.clone()?, c.new.clone()?)))
        .collect()
}

// ---- helpers ----------------------------------------------------------------------

/// New values for "Renumber sequentially": the rows `targets` (indexes into
/// `rows`), in the order of their current value, get `start`,
/// `start + step`, ... Rows whose key is `NULL` are skipped. Returns
/// `(row, new value)` pairs.
pub fn renumber(
    spec: &ValueSpec,
    rows: &[ParentRow],
    targets: &[usize],
    start: i64,
    step: i64,
) -> Result<Vec<(usize, String)>, String> {
    if !spec.kind.is_integer() {
        return Err("renumbering needs an integer column".into());
    }
    if step == 0 {
        return Err("the step must not be 0".into());
    }
    let mut order: Vec<(i64, usize)> = targets
        .iter()
        .filter_map(|&i| Some((rows.get(i)?.value.as_ref()?.parse().ok()?, i)))
        .collect();
    order.sort_unstable();
    order.dedup();
    let mut out = Vec::with_capacity(order.len());
    for (n, &(_, i)) in order.iter().enumerate() {
        let v = i128::from(start) + i128::from(step) * n as i128;
        let (lo, hi) = spec.range.unwrap_or((i64::MIN, i64::MAX));
        if v < i128::from(lo) || v > i128::from(hi) {
            return Err(format!(
                "{} rows from {start} in steps of {step} leave the column's range ({lo} .. {hi})",
                order.len()
            ));
        }
        out.push((i, v.to_string()));
    }
    Ok(out)
}

/// "Shift by offset": add `offset` to the inputs `targets` (indexes into
/// `inputs`) that are integers. Results out of range are kept so
/// validation reports them.
pub fn shift(inputs: &mut [String], targets: &[usize], offset: i64) {
    for &i in targets {
        let Some(s) = inputs.get_mut(i) else { continue };
        if let Ok(v) = s.trim().parse::<i64>() {
            *s = (i128::from(v) + i128::from(offset)).to_string();
        }
    }
}

// ---- temporary values ---------------------------------------------------------------

/// Where integer temporary values come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TmpStrategy {
    /// Negative values below every value in use (and below 0).
    BelowMin,
    /// Values above every value in use (for columns whose `CHECK`
    /// constraints reject negative values).
    AboveMax,
}

impl TmpStrategy {
    pub fn label(self) -> &'static str {
        match self {
            Self::BelowMin => "below the minimum (negative)",
            Self::AboveMax => "above the maximum",
        }
    }

    /// `AboveMax` when a two-phase column has a `CHECK` constraint (most
    /// often `CHECK (id > 0)`), else `BelowMin`.
    pub fn default_for(target: &RemapTarget) -> Self {
        if target
            .columns
            .iter()
            .any(|c| c.two_phase() && !c.checks.is_empty())
        {
            Self::AboveMax
        } else {
            Self::BelowMin
        }
    }
}

/// Every value present in any remapped column, plus the new values: the
/// temporary values must avoid all of them.
pub fn used_values(target: &RemapTarget, validation: &Validation) -> HashSet<String> {
    let mut used: HashSet<String> = target.rows.iter().filter_map(|r| r.value.clone()).collect();
    for m in &target.refs {
        used.extend(m.keys().cloned());
    }
    used.extend(validation.rows.iter().filter_map(|r| r.new.clone()));
    used
}

/// `count` distinct temporary values, none of them in `used`, that fit the
/// column (range or length).
pub fn temp_values(
    spec: &ValueSpec,
    strategy: TmpStrategy,
    count: usize,
    used: &HashSet<String>,
) -> Result<Vec<String>, String> {
    match spec.kind {
        ValueKind::Int2 | ValueKind::Int4 | ValueKind::Int8 => {
            let (lo, hi) = spec.range.unwrap_or((i64::MIN, i64::MAX));
            let ints = used.iter().filter_map(|v| v.parse::<i64>().ok());
            let n = count as i128;
            let values: Vec<i128> = match strategy {
                TmpStrategy::BelowMin => {
                    let least = ints.fold(0, i64::min);
                    // Strictly below LEAST(0, every value in use).
                    let first = i128::from(least) - 1;
                    if first - n + 1 < i128::from(lo) {
                        return Err(format!(
                            "no room for {count} temporary values below {least} (minimum {lo}); \
                             use temporary values above the maximum"
                        ));
                    }
                    (0..n).map(|i| first - i).collect()
                }
                TmpStrategy::AboveMax => {
                    let greatest = ints.fold(0, i64::max);
                    let first = i128::from(greatest) + 1;
                    if first + n - 1 > i128::from(hi) {
                        return Err(format!(
                            "no room for {count} temporary values above {greatest} (maximum {hi}); \
                             use temporary values below the minimum"
                        ));
                    }
                    (0..n).map(|i| first + i).collect()
                }
            };
            Ok(values.iter().map(i128::to_string).collect())
        }
        ValueKind::Text => text_temp_values(spec.max_len, count, used),
        ValueKind::Uuid => {
            let mut out = Vec::with_capacity(count);
            let mut seen = HashSet::new();
            while out.len() < count {
                let u = random_uuid_v4();
                if !used.contains(&u) && seen.insert(u.clone()) {
                    out.push(u);
                }
            }
            Ok(out)
        }
    }
}

fn base36(mut n: usize) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut s = Vec::new();
    loop {
        s.push(DIGITS[n % 36]);
        n /= 36;
        if n == 0 {
            break;
        }
    }
    s.reverse();
    String::from_utf8(s).unwrap_or_default()
}

/// Sentinels `~remap~0`, `~remap~1`, ... shortened (`~0`, then bare
/// digits) when the column is too narrow, skipping values in use.
fn text_temp_values(
    max_len: Option<usize>,
    count: usize,
    used: &HashSet<String>,
) -> Result<Vec<String>, String> {
    let fits = |s: &str| max_len.is_none_or(|m| s.chars().count() <= m);
    let mut out = Vec::with_capacity(count);
    let mut i = 0usize;
    let limit = count + used.len() + 10_000;
    while out.len() < count {
        if i > limit {
            return Err(format!(
                "cannot find {count} unused temporary values that fit {} characters",
                max_len.unwrap_or(0)
            ));
        }
        let digits = base36(i);
        i += 1;
        let candidate = [format!("~remap~{digits}"), format!("~{digits}"), digits]
            .into_iter()
            .find(|s| fits(s));
        let Some(candidate) = candidate else {
            continue;
        };
        if !used.contains(&candidate) && !out.contains(&candidate) {
            out.push(candidate);
        }
    }
    Ok(out)
}

/// A random version 4 UUID. The randomness comes from the standard
/// library's randomly keyed SipHash (no extra dependency).
pub fn random_uuid_v4() -> String {
    let word = |salt: u64| {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(salt);
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default(),
        );
        h.finish()
    };
    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&word(1).to_le_bytes());
    b[8..].copy_from_slice(&word(2).to_le_bytes());
    b[6] = (b[6] & 0x0f) | 0x40; // version 4
    b[8] = (b[8] & 0x3f) | 0x80; // RFC 4122 variant
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// One staged change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemapEntry {
    pub old: String,
    pub tmp: String,
    pub new: String,
}

/// Pair each `(old, new)` with a temporary value.
pub fn entries(
    spec: &ValueSpec,
    strategy: TmpStrategy,
    mapping: &[(String, String)],
    used: &HashSet<String>,
) -> Result<Vec<RemapEntry>, String> {
    let tmp = temp_values(spec, strategy, mapping.len(), used)?;
    Ok(mapping
        .iter()
        .zip(tmp)
        .map(|((old, new), tmp)| RemapEntry {
            old: old.clone(),
            tmp,
            new: new.clone(),
        })
        .collect())
}

// ---- script ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScriptOptions {
    /// `setval` the target column's sequence to the new maximum.
    pub resync_sequence: bool,
}

/// Which pass of an `UPDATE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// `old -> tmp`.
    ToTemp,
    /// `tmp -> new`.
    FromTemp,
    /// `old -> new` (columns without a unique constraint).
    Direct,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatementKind {
    Setup,
    Lock,
    Stage,
    Guard,
    DropFk(usize),
    IdentityByDefault(usize),
    Update { column: usize, phase: Phase },
    IdentityAlways(usize),
    AddFk(usize),
    Sequence,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemapStatement {
    pub kind: StatementKind,
    /// One line (the first line labels the statement in dry runs).
    pub comment: String,
    pub sql: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RemapScript {
    pub statements: Vec<RemapStatement>,
    /// Number of remapped values.
    pub entries: usize,
    /// The sequence is resynced.
    pub resyncs_sequence: bool,
}

/// What the script's header shows.
#[derive(Debug, Clone, Default)]
pub struct RemapHeader {
    pub database: String,
    pub generated: String,
}

fn map_table() -> String {
    format!("pg_temp.{}", quote_ident(MAP_TABLE))
}

fn sql_list<'a>(values: impl IntoIterator<Item = &'a str>) -> String {
    values
        .into_iter()
        .map(quote_literal)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Build the script for `entries` (non-empty) on `target`.
pub fn script(target: &RemapTarget, entries: &[RemapEntry], options: ScriptOptions) -> RemapScript {
    let mut st = Vec::new();
    let mut push = |kind, comment: String, sql: String| {
        st.push(RemapStatement { kind, comment, sql });
    };
    let t = target.target();
    let map = map_table();

    push(
        StatementKind::Setup,
        format!("Give up instead of waiting more than {LOCK_TIMEOUT} for a lock"),
        format!("SET LOCAL lock_timeout = {}", quote_literal(LOCK_TIMEOUT)),
    );

    let tables = target.tables();
    push(
        StatementKind::Lock,
        "Lock every table involved (target first) so no row changes mid-remap; dropping \
         and adding foreign keys needs these locks anyway"
            .into(),
        format!(
            "LOCK TABLE {} IN ACCESS EXCLUSIVE MODE",
            tables
                .iter()
                .map(|c| c.qualified_table())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    );

    let ty = &t.base_type_sql;
    push(
        StatementKind::Stage,
        format!("Mapping table: {} changed value(s)", entries.len()),
        format!(
            "CREATE TEMP TABLE {} (\n    old_val {ty} NOT NULL PRIMARY KEY,\n    \
             tmp_val {ty} NOT NULL UNIQUE,\n    new_val {ty} NOT NULL UNIQUE\n) ON COMMIT DROP",
            quote_ident(MAP_TABLE)
        ),
    );
    for chunk in entries.chunks(STAGE_BATCH) {
        let rows: Vec<String> = chunk
            .iter()
            .map(|e| {
                format!(
                    "    ({})",
                    sql_list([e.old.as_str(), e.tmp.as_str(), e.new.as_str()])
                )
            })
            .collect();
        push(
            StatementKind::Stage,
            "old -> temporary -> new".into(),
            format!(
                "INSERT INTO {map} (old_val, tmp_val, new_val) VALUES\n{}",
                rows.join(",\n")
            ),
        );
    }
    push(
        StatementKind::Stage,
        "Statistics for the joins below".into(),
        format!("ANALYZE {map}"),
    );

    // Temporary values must be unused in every two-phase column.
    let checks: Vec<String> = target
        .columns
        .iter()
        .filter(|c| c.two_phase())
        .map(|c| {
            format!(
                "EXISTS (SELECT 1 FROM {} AS x JOIN {map} AS m ON x.{} = m.tmp_val)",
                c.qualified_table(),
                c.quoted_column()
            )
        })
        .collect();
    let body = format!(
        "\nBEGIN\n    IF {}\n    THEN\n        RAISE EXCEPTION 'key remap: a temporary value is already \
         in use; reload the table and generate the script again';\n    END IF;\nEND\n",
        checks.join("\n       OR ")
    );
    let tag = dollar_quote_tag(&body);
    push(
        StatementKind::Guard,
        "Stop if a temporary value is already in use (the data changed since the script \
         was generated)"
            .into(),
        format!("DO {tag}{body}{tag}"),
    );

    for (i, fk) in target.fks.iter().enumerate() {
        push(
            StatementKind::DropFk(i),
            format!(
                "Drop {} on {}.{} (recreated below)",
                fk.name, fk.child_schema, fk.child_table
            ),
            format!(
                "ALTER TABLE {} DROP CONSTRAINT {}",
                fk.child_qualified(),
                quote_ident(&fk.name)
            ),
        );
    }

    let always: Vec<usize> = (0..target.columns.len())
        .filter(|&c| target.columns[c].identity == Identity::Always)
        .collect();
    for &c in &always {
        let col = &target.columns[c];
        push(
            StatementKind::IdentityByDefault(c),
            format!(
                "{} is GENERATED ALWAYS AS IDENTITY: allow explicit values for now",
                col.display()
            ),
            format!(
                "ALTER TABLE {} ALTER COLUMN {} SET GENERATED BY DEFAULT",
                col.qualified_table(),
                col.quoted_column()
            ),
        );
    }

    for (c, col) in target.columns.iter().enumerate() {
        let update = |from: &str, to: &str| {
            format!(
                "UPDATE {} AS x SET {} = m.{to}\nFROM {map} AS m\nWHERE x.{} = m.{from}",
                col.qualified_table(),
                col.quoted_column(),
                col.quoted_column()
            )
        };
        let what = if col.is_target() {
            "target column".to_owned()
        } else if col.unique.is_empty() {
            "references".to_owned()
        } else {
            format!("references, unique ({})", col.unique.join(", "))
        };
        if col.two_phase() {
            push(
                StatementKind::Update {
                    column: c,
                    phase: Phase::ToTemp,
                },
                format!("{} ({what}), phase 1: old -> temporary", col.display()),
                update("old_val", "tmp_val"),
            );
            push(
                StatementKind::Update {
                    column: c,
                    phase: Phase::FromTemp,
                },
                format!("{} ({what}), phase 2: temporary -> new", col.display()),
                update("tmp_val", "new_val"),
            );
        } else {
            push(
                StatementKind::Update {
                    column: c,
                    phase: Phase::Direct,
                },
                format!("{} ({what}): old -> new", col.display()),
                update("old_val", "new_val"),
            );
        }
    }

    for &c in &always {
        let col = &target.columns[c];
        push(
            StatementKind::IdentityAlways(c),
            format!("Restore GENERATED ALWAYS on {}", col.display()),
            format!(
                "ALTER TABLE {} ALTER COLUMN {} SET GENERATED ALWAYS",
                col.qualified_table(),
                col.quoted_column()
            ),
        );
    }

    for (i, fk) in target.fks.iter().enumerate() {
        push(
            StatementKind::AddFk(i),
            format!(
                "Recreate {} on {}.{} (every reference is validated)",
                fk.name, fk.child_schema, fk.child_table
            ),
            format!(
                "ALTER TABLE {} ADD CONSTRAINT {} {}",
                fk.child_qualified(),
                quote_ident(&fk.name),
                fk.definition
            ),
        );
    }

    let resync = options.resync_sequence && target.sequence.is_some() && t.kind.is_integer();
    if resync {
        let table = quote_literal(&t.qualified_table());
        let column = quote_literal(&t.column);
        let max = format!(
            "(SELECT max({}) FROM {})",
            t.quoted_column(),
            t.qualified_table()
        );
        push(
            StatementKind::Sequence,
            format!(
                "Resync {} to the new maximum (the next value continues after it)",
                target.sequence.as_deref().unwrap_or_default()
            ),
            format!(
                "SELECT setval(pg_get_serial_sequence({table}, {column}), COALESCE({max}, 1), \
                 {max} IS NOT NULL)"
            ),
        );
    }

    RemapScript {
        statements: st,
        entries: entries.len(),
        resyncs_sequence: resync,
    }
}

/// Rows an `UPDATE` of column `column` should change, from the loaded
/// reference counts.
pub fn expected_rows(target: &RemapTarget, entries: &[RemapEntry], column: usize) -> u64 {
    if column == 0 {
        let present: HashSet<&str> = target
            .rows
            .iter()
            .filter_map(|r| r.value.as_deref())
            .collect();
        return entries
            .iter()
            .filter(|e| present.contains(e.old.as_str()))
            .count() as u64;
    }
    entries.iter().map(|e| target.refs_of(column, &e.old)).sum()
}

impl RemapScript {
    /// The script as text: header, `BEGIN;`, statements, `COMMIT;`.
    pub fn render(
        &self,
        target: &RemapTarget,
        entries: &[RemapEntry],
        header: &RemapHeader,
    ) -> String {
        let t = target.target();
        let mut s = String::new();
        let _ = writeln!(s, "-- Key / value remap generated by PG Workbench");
        if !header.database.is_empty() {
            let _ = writeln!(s, "-- Database: {}", header.database);
        }
        if !header.generated.is_empty() {
            let _ = writeln!(s, "-- Generated: {}", header.generated);
        }
        let _ = writeln!(
            s,
            "-- Column: {} ({}), {} value(s) change",
            t.display(),
            t.type_sql,
            entries.len()
        );
        for e in entries.iter().take(10) {
            let _ = writeln!(s, "--   {} -> {}", e.old, e.new);
        }
        if entries.len() > 10 {
            let _ = writeln!(s, "--   ... ({} more)", entries.len() - 10);
        }
        if target.columns.len() > 1 {
            let _ = writeln!(s, "-- Referencing columns updated (rows previewed):");
            for (c, col) in target.columns.iter().enumerate().skip(1) {
                let _ = writeln!(
                    s,
                    "--   {} ({} row(s){})",
                    col.display(),
                    expected_rows(target, entries, c),
                    if col.two_phase() { ", two-phase" } else { "" }
                );
            }
        } else {
            let _ = writeln!(s, "-- No foreign key references this column.");
        }
        let _ = writeln!(
            s,
            "-- Foreign keys dropped and recreated: {}",
            target.fks.len()
        );
        match (&target.sequence, self.resyncs_sequence) {
            (Some(seq), true) => {
                let _ = writeln!(s, "-- Sequence {seq}: resynced to the new maximum");
            }
            (Some(seq), false) => {
                let _ = writeln!(s, "-- Sequence {seq}: not changed");
            }
            (None, _) => {}
        }
        let _ = writeln!(
            s,
            "--\n-- Everything runs in one transaction: if any statement fails (a lock times \
             out, a\n-- recreated foreign key finds a broken reference, ...) nothing changes.\n\
             -- References the database does not know about (ids stored without a foreign\n\
             -- key, in other databases, files or caches) are NOT updated."
        );
        s.push_str("\nBEGIN;\n");
        for st in &self.statements {
            s.push('\n');
            for line in st.comment.lines() {
                let _ = writeln!(s, "-- {line}");
            }
            let _ = writeln!(s, "{};", st.sql);
        }
        s.push_str("\nCOMMIT;\n");
        s
    }

    /// Label of statement `i` for dry-run results.
    pub fn label(&self, i: usize) -> String {
        self.statements
            .get(i)
            .map(|s| s.comment.lines().next().unwrap_or_default().to_owned())
            .unwrap_or_default()
    }
}

// ---- warnings ---------------------------------------------------------------------------

/// Safety notes for the remap of `target` (`changed` values).
pub fn warnings(
    target: &RemapTarget,
    changed: usize,
    strategy: TmpStrategy,
    resync: bool,
) -> Vec<SafetyWarning> {
    let mut w = Vec::new();
    let t = target.target();
    let mut triggers: Vec<String> = Vec::new();
    for c in target.tables() {
        if !c.update_triggers.is_empty() {
            triggers.push(format!(
                "{}: {}",
                c.table_display(),
                c.update_triggers.join(", ")
            ));
        }
    }
    if !triggers.is_empty() {
        w.push(SafetyWarning::new(
            Severity::Warning,
            "UPDATE triggers will fire",
            format!(
                "{}\nThey run for every updated row; on two-phase columns (the target and \
                 unique referencing columns) twice, once with the temporary value.",
                triggers.join("\n")
            ),
        ));
    }
    for c in target
        .columns
        .iter()
        .filter(|c| c.identity == Identity::Always)
    {
        w.push(SafetyWarning::new(
            Severity::Info,
            format!("{} is GENERATED ALWAYS AS IDENTITY", c.display()),
            "The script switches it to GENERATED BY DEFAULT for the update and restores \
             GENERATED ALWAYS before committing.",
        ));
    }
    let unique: Vec<String> = target
        .columns
        .iter()
        .skip(1)
        .filter(|c| !c.unique.is_empty())
        .map(|c| format!("{} ({})", c.display(), c.unique.join(", ")))
        .collect();
    if !unique.is_empty() {
        w.push(SafetyWarning::new(
            Severity::Info,
            "Unique referencing columns",
            format!(
                "{}\nThese are updated in two phases (old -> temporary -> new), like the \
                 target column, so their unique constraints never collide.",
                unique.join("\n")
            ),
        ));
    }
    let cascading: Vec<String> = target
        .cascading_fks()
        .map(|f| format!("{} on {}.{}", f.name, f.child_schema, f.child_table))
        .collect();
    if !cascading.is_empty() {
        w.push(SafetyWarning::new(
            Severity::Info,
            "ON UPDATE CASCADE foreign keys",
            format!(
                "{}\nThey are dropped during the remap and recreated unchanged; the script \
                 updates the referencing rows itself.",
                cascading.join("\n")
            ),
        ));
    }
    let checks: Vec<String> = target
        .columns
        .iter()
        .filter(|c| c.two_phase() && !c.checks.is_empty())
        .map(|c| format!("{}: {}", c.display(), c.checks.join(", ")))
        .collect();
    if !checks.is_empty() {
        w.push(SafetyWarning::new(
            Severity::Warning,
            "CHECK constraints on remapped columns",
            format!(
                "{}\nThe temporary values ({}) must pass these checks; the dry run shows \
                 whether they do. Switch the temporary values if it fails.",
                checks.join("\n"),
                if t.kind.is_integer() {
                    strategy.label()
                } else {
                    "sentinel strings / random UUIDs"
                }
            ),
        ));
    }
    let rls: Vec<String> = target
        .tables()
        .iter()
        .filter(|c| c.row_security)
        .map(|c| c.table_display())
        .collect();
    if !rls.is_empty() {
        w.push(SafetyWarning::new(
            Severity::Warning,
            "Row-level security",
            format!(
                "{}\nPolicies can hide rows from the updates; a recreated foreign key then \
                 fails. Run as the table owner or a role that bypasses RLS.",
                rls.join("\n")
            ),
        ));
    }
    match (&target.sequence, t.kind.is_integer()) {
        (Some(seq), true) if resync => w.push(SafetyWarning::new(
            Severity::Info,
            "Sequence resync",
            format!(
                "{seq} is set to the column's new maximum, so new rows continue right after \
                 it, even if the sequence was further ahead before."
            ),
        )),
        (Some(seq), true) => w.push(SafetyWarning::new(
            Severity::Warning,
            "Sequence not resynced",
            format!(
                "{seq} keeps its position. If new values are above it, inserting new rows \
                 will fail with duplicate keys."
            ),
        )),
        _ => {}
    }
    let fk_tables = target.tables().len().saturating_sub(1);
    w.push(SafetyWarning::new(
        Severity::Info,
        "Tables are locked for the whole remap",
        format!(
            "{} table(s) are locked ACCESS EXCLUSIVE (no reads or writes) until COMMIT. \
             Recreating {} foreign key(s) re-checks every referencing row.",
            fk_tables + 1,
            target.fks.len()
        ),
    ));
    w.push(SafetyWarning::new(
        Severity::Info,
        "Soft references are not updated",
        "Values stored without a foreign key (application-level ids, other databases, \
         caches, files, URLs) keep pointing at the old values.",
    ));
    if changed == 0 {
        w.push(SafetyWarning::new(
            Severity::Blocker,
            "Nothing to remap",
            "Edit a New Value, or use Renumber / Shift.",
        ));
    }
    w.sort_by_key(|w| std::cmp::Reverse(w.severity));
    w
}

/// Foreign keys whose `ON UPDATE` action is not the default, for badges.
pub fn on_update_badge(action: RefAction) -> Option<&'static str> {
    match action {
        RefAction::Cascade => Some("ON UPDATE CASCADE"),
        RefAction::NoAction => None,
        RefAction::Restrict => Some("ON UPDATE RESTRICT"),
        RefAction::SetNull => Some("ON UPDATE SET NULL"),
        RefAction::SetDefault => Some("ON UPDATE SET DEFAULT"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::remap::{RemapColumn, RemapFk};

    fn column(table: &str, name: &str, kind: ValueKind, depth: usize) -> RemapColumn {
        RemapColumn {
            oid: match table {
                "category" => 1,
                "product" => 2,
                "category_info" => 3,
                _ => 9,
            },
            schema: "app".into(),
            table: table.into(),
            column: name.into(),
            type_sql: kind.label().into(),
            base_type_sql: kind.label().into(),
            kind,
            max_len: None,
            identity: Identity::None,
            not_null: true,
            unique: Vec::new(),
            checks: Vec::new(),
            update_triggers: Vec::new(),
            row_security: false,
            depth,
        }
    }

    fn rows(values: &[i64]) -> Vec<ParentRow> {
        values
            .iter()
            .map(|v| ParentRow {
                value: Some(v.to_string()),
                context: Vec::new(),
            })
            .collect()
    }

    /// category(id) <- product.category_id, category.parent_id (self),
    /// category_info.category_id (its primary key).
    fn target(values: &[i64]) -> RemapTarget {
        let mut id = column("category", "id", ValueKind::Int4, 0);
        id.unique = vec!["category_pkey".into()];
        let mut info = column("category_info", "category_id", ValueKind::Int4, 1);
        info.unique = vec!["category_info_pkey".into()];
        let fk = |name: &str, table: &str, oid: u32, col: &str, child: usize| RemapFk {
            name: name.into(),
            child_schema: "app".into(),
            child_table: table.into(),
            child_oid: oid,
            definition: format!("FOREIGN KEY ({col}) REFERENCES app.category(id)"),
            on_update: RefAction::NoAction,
            on_delete: RefAction::NoAction,
            child_columns: vec![col.into()],
            parent_columns: vec!["id".into()],
            links: vec![(0, child)],
        };
        let mut refs = vec![HashMap::new(); 4];
        refs[1].insert("3".to_owned(), 10);
        refs[1].insert("4".to_owned(), 5);
        refs[2].insert("3".to_owned(), 2);
        refs[3].insert("5".to_owned(), 1);
        RemapTarget {
            oid: 1,
            schema: "app".into(),
            table: "category".into(),
            columns: vec![
                id,
                column("product", "category_id", ValueKind::Int8, 1),
                column("category", "parent_id", ValueKind::Int4, 1),
                info,
            ],
            fks: vec![
                fk("product_category_fk", "product", 2, "category_id", 1),
                fk("category_parent_fk", "category", 1, "parent_id", 2),
                fk("category_info_fk", "category_info", 3, "category_id", 3),
            ],
            sequence: Some("app.category_id_seq".into()),
            context_names: Vec::new(),
            rows: rows(values),
            refs,
        }
    }

    fn inputs(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| (*s).to_owned()).collect()
    }

    /// Simulate the script's statements on a set of key values: phase 1
    /// moves old -> tmp, phase 2 tmp -> new; every intermediate state must
    /// be free of duplicates.
    fn simulate(values: &[i64], entries: &[RemapEntry]) -> Vec<i64> {
        let mut state: Vec<i64> = values.to_vec();
        let no_dupes = |s: &[i64]| {
            let set: HashSet<_> = s.iter().collect();
            set.len() == s.len()
        };
        for (from, to) in [(0, 1), (1, 2)] {
            for v in &mut state {
                let pick = |e: &RemapEntry, i: usize| -> i64 {
                    [&e.old, &e.tmp, &e.new][i].parse().unwrap()
                };
                if let Some(e) = entries.iter().find(|e| pick(e, from) == *v) {
                    *v = pick(e, to);
                }
            }
            assert!(no_dupes(&state), "collision after a phase: {state:?}");
        }
        state
    }

    #[test]
    fn overlapping_renumber_uses_unused_negative_temporaries() {
        let t = target(&[3, 4, 5, 6]);
        let spec = ValueSpec::of(&t);
        let new = renumber(&spec, &t.rows, &[0, 1, 2, 3], 1, 1).unwrap();
        let input: Vec<String> = new.into_iter().map(|(_, v)| v).collect();
        assert_eq!(input, ["1", "2", "3", "4"]);
        let v = validate(&spec, &t.rows, &input);
        assert!(v.ok(), "{v:?}");
        assert_eq!(v.changed, 4);
        let map = mapping(&t.rows, &v);
        assert_eq!(map[0], ("3".into(), "1".into()));
        let used = used_values(&t, &v);
        let e = entries(&spec, TmpStrategy::BelowMin, &map, &used).unwrap();
        let tmps: Vec<i64> = e.iter().map(|e| e.tmp.parse().unwrap()).collect();
        assert_eq!(tmps, [-1, -2, -3, -4]);
        for x in &tmps {
            assert!(!used.contains(&x.to_string()));
        }
        assert_eq!(simulate(&[3, 4, 5, 6], &e), [1, 2, 3, 4]);
    }

    #[test]
    fn swap_is_collision_free() {
        let t = target(&[1, 2, 7]);
        let spec = ValueSpec::of(&t);
        let v = validate(&spec, &t.rows, &inputs(&["2", "1", "7"]));
        assert!(v.ok(), "{v:?}");
        let map = mapping(&t.rows, &v);
        assert_eq!(map, [("1".into(), "2".into()), ("2".into(), "1".into())]);
        let e = entries(&spec, TmpStrategy::BelowMin, &map, &used_values(&t, &v)).unwrap();
        assert_eq!(simulate(&[1, 2, 7], &e), [2, 1, 7]);
        // Negative values in use push the temporaries further down.
        let t = target(&[-5, 1]);
        let v = validate(&spec, &t.rows, &inputs(&["-5", "-1"]));
        let map = mapping(&t.rows, &v);
        let e = entries(&spec, TmpStrategy::BelowMin, &map, &used_values(&t, &v)).unwrap();
        assert_eq!(e[0].tmp, "-6");
        // Above the maximum: above the referencing values (3, 4, 5) too.
        let e = entries(&spec, TmpStrategy::AboveMax, &map, &used_values(&t, &v)).unwrap();
        assert_eq!(e[0].tmp, "6");
    }

    #[test]
    fn validation_catches_duplicates_types_and_ranges() {
        let t = target(&[3, 4, 5]);
        let spec = ValueSpec::of(&t);
        // 3 -> 4 collides with the untouched row 4.
        let v = validate(&spec, &t.rows, &inputs(&["4", "4", "5"]));
        assert_eq!(v.errors, 2);
        assert!(v.rows[0].error.as_ref().unwrap().contains("already has"));
        let v = validate(&spec, &t.rows, &inputs(&["x", "", "+05"]));
        assert!(v.rows[0].error.as_ref().unwrap().contains("not an integer"));
        assert_eq!(v.rows[1].error.as_deref(), Some("empty value"));
        // "+05" is 5: unchanged.
        assert!(!v.rows[2].changed && v.rows[2].error.is_none());
        // The int8 referencing column does not widen the int4 target.
        let v = validate(&spec, &t.rows, &inputs(&["3000000000", "4", "5"]));
        assert!(v.rows[0].error.as_ref().unwrap().contains("out of range"));
        assert!(renumber(&spec, &t.rows, &[0, 1], i64::from(i32::MAX), 1).is_err());
        let mut v = inputs(&["3", "x", "7"]);
        shift(&mut v, &[0, 1], -2);
        assert_eq!(v, ["1", "x", "7"]);
    }

    #[test]
    fn helpers_on_a_subset_open_a_gap() {
        // Make room for a new id 4: shift rows 4.. (indexes 3..) up by one.
        let t = target(&[1, 2, 3, 4, 5, 6]);
        let spec = ValueSpec::of(&t);
        let mut input: Vec<String> = t.rows.iter().map(|r| r.value.clone().unwrap()).collect();
        shift(&mut input, &[3, 4, 5], 1);
        assert_eq!(input, ["1", "2", "3", "5", "6", "7"]);
        let v = validate(&spec, &t.rows, &input);
        assert!(v.ok(), "{v:?}");
        assert_eq!(v.changed, 3);
        let map = mapping(&t.rows, &v);
        let e = entries(&spec, TmpStrategy::BelowMin, &map, &used_values(&t, &v)).unwrap();
        assert_eq!(simulate(&[1, 2, 3, 4, 5, 6], &e), [1, 2, 3, 5, 6, 7]);
        // Shifting into an untouched row is a duplicate.
        let mut input: Vec<String> = t.rows.iter().map(|r| r.value.clone().unwrap()).collect();
        shift(&mut input, &[3, 4], 1);
        let v = validate(&spec, &t.rows, &input);
        assert!(v.rows[4].error.as_ref().unwrap().contains("already has"));
        // Renumber only some rows, in the order of their current value,
        // whatever order the indexes come in.
        let new = renumber(&spec, &t.rows, &[5, 3, 4], 10, 5).unwrap();
        assert_eq!(new, [(3, "10".into()), (4, "15".into()), (5, "20".into())]);
        assert!(renumber(&spec, &t.rows, &[], 1, 1).unwrap().is_empty());
    }

    #[test]
    fn text_and_uuid_values() {
        let spec = ValueSpec {
            kind: ValueKind::Text,
            range: None,
            max_len: Some(3),
        };
        assert!(spec.canonical("abcd").unwrap_err().contains("too long"));
        let used: HashSet<String> = ["~0", "~1"].map(String::from).into();
        let tmp = temp_values(&spec, TmpStrategy::BelowMin, 3, &used).unwrap();
        assert_eq!(tmp, ["~2", "~3", "~4"]);
        let wide = ValueSpec {
            max_len: None,
            ..spec
        };
        assert_eq!(
            temp_values(&wide, TmpStrategy::BelowMin, 1, &HashSet::new()).unwrap(),
            ["~remap~0"]
        );

        let spec = ValueSpec {
            kind: ValueKind::Uuid,
            range: None,
            max_len: None,
        };
        assert_eq!(
            spec.canonical("{A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11}")
                .unwrap(),
            "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"
        );
        assert!(spec.canonical("a0eebc99").is_err());
        let tmp = temp_values(&spec, TmpStrategy::BelowMin, 50, &HashSet::new()).unwrap();
        let distinct: HashSet<_> = tmp.iter().collect();
        assert_eq!(distinct.len(), 50);
        for u in &tmp {
            assert_eq!(spec.canonical(u).as_ref(), Ok(u));
            assert_eq!(&u[14..15], "4", "version 4: {u}");
            assert!("89ab".contains(&u[19..20]), "variant: {u}");
        }
    }

    #[test]
    fn script_order_two_phase_and_self_reference() {
        let t = target(&[3, 4, 5]);
        let spec = ValueSpec::of(&t);
        let v = validate(&spec, &t.rows, &inputs(&["1", "2", "3"]));
        let map = mapping(&t.rows, &v);
        let e = entries(&spec, TmpStrategy::BelowMin, &map, &used_values(&t, &v)).unwrap();
        let s = script(
            &t,
            &e,
            ScriptOptions {
                resync_sequence: true,
            },
        );
        let sql = s.render(&t, &e, &RemapHeader::default());
        let pos = |needle: &str| {
            sql.find(needle)
                .unwrap_or_else(|| panic!("missing {needle:?} in\n{sql}"))
        };
        assert!(sql.contains("\nBEGIN;\n") && sql.trim_end().ends_with("COMMIT;"));
        assert!(
            pos("LOCK TABLE app.category, app.product, app.category_info") < pos("CREATE TEMP")
        );
        assert!(sql.contains("('3', '-1', '1')"), "{sql}");
        assert!(pos("DO $") < pos("DROP CONSTRAINT"));
        // Every FK dropped before the first update and re-added after the last.
        let first_update = pos("UPDATE ");
        let last_update = sql.rfind("UPDATE ").unwrap();
        for fk in [
            "product_category_fk",
            "category_parent_fk",
            "category_info_fk",
        ] {
            assert!(pos(&format!("DROP CONSTRAINT {fk}")) < first_update);
            assert!(pos(&format!("ADD CONSTRAINT {fk}")) > last_update);
        }
        let kinds: Vec<StatementKind> = s.statements.iter().map(|s| s.kind).collect();
        let phases = |c: usize| -> Vec<Phase> {
            kinds
                .iter()
                .filter_map(|k| match k {
                    StatementKind::Update { column, phase } if *column == c => Some(*phase),
                    _ => None,
                })
                .collect()
        };
        // Target and the unique child: two phases; plain and self-ref: one.
        assert_eq!(phases(0), [Phase::ToTemp, Phase::FromTemp]);
        assert_eq!(phases(3), [Phase::ToTemp, Phase::FromTemp]);
        assert_eq!(phases(1), [Phase::Direct]);
        assert_eq!(phases(2), [Phase::Direct]);
        assert!(sql.contains(
            "UPDATE app.category AS x SET parent_id = m.new_val\nFROM pg_temp._key_remap AS m\n\
             WHERE x.parent_id = m.old_val;"
        ));
        assert!(sql.contains(
            "UPDATE app.category_info AS x SET category_id = m.tmp_val\n\
             FROM pg_temp._key_remap AS m\nWHERE x.category_id = m.old_val;"
        ));
        // The guard checks the two-phase columns only.
        assert!(sql.contains("FROM app.category_info AS x JOIN pg_temp._key_remap"));
        assert!(!sql.contains("FROM app.product AS x JOIN pg_temp._key_remap"));
        assert_eq!(expected_rows(&t, &e, 1), 15);
        assert_eq!(expected_rows(&t, &e, 2), 2);
        assert_eq!(expected_rows(&t, &e, 3), 1);
        assert!(!sql.contains("GENERATED"), "no identity column");
    }

    #[test]
    fn identity_always_is_toggled_and_restored() {
        let mut t = target(&[3, 4]);
        t.columns[0].identity = Identity::Always;
        let spec = ValueSpec::of(&t);
        let v = validate(&spec, &t.rows, &inputs(&["1", "2"]));
        let map = mapping(&t.rows, &v);
        let e = entries(&spec, TmpStrategy::BelowMin, &map, &used_values(&t, &v)).unwrap();
        let sql = script(
            &t,
            &e,
            ScriptOptions {
                resync_sequence: true,
            },
        )
        .render(&t, &e, &RemapHeader::default());
        let off = sql
            .find("ALTER TABLE app.category ALTER COLUMN id SET GENERATED BY DEFAULT;")
            .unwrap();
        let on = sql
            .find("ALTER TABLE app.category ALTER COLUMN id SET GENERATED ALWAYS;")
            .unwrap();
        let first_update = sql.find("UPDATE app.category AS x SET id").unwrap();
        let last_update = sql.rfind("UPDATE ").unwrap();
        assert!(off < first_update && last_update < on, "{sql}");
        assert!(on < sql.find("ADD CONSTRAINT").unwrap());
        let w = warnings(&t, 2, TmpStrategy::BelowMin, true);
        assert!(w.iter().any(|w| w.title.contains("GENERATED ALWAYS")));
    }

    #[test]
    fn sequence_setval_and_quoting() {
        let mut t = target(&[3]);
        t.schema = "Sales Data".into();
        t.table = "Category".into();
        t.columns[0].schema = "Sales Data".into();
        t.columns[0].table = "Category".into();
        t.columns[0].column = "ID".into();
        t.columns.truncate(1);
        t.fks.clear();
        t.refs.truncate(1);
        let spec = ValueSpec::of(&t);
        let v = validate(&spec, &t.rows, &inputs(&["1"]));
        let map = mapping(&t.rows, &v);
        let e = entries(&spec, TmpStrategy::BelowMin, &map, &used_values(&t, &v)).unwrap();
        let s = script(
            &t,
            &e,
            ScriptOptions {
                resync_sequence: true,
            },
        );
        let sql = s.render(&t, &e, &RemapHeader::default());
        // The table name is parsed as SQL (quoted identifiers inside the
        // literal); the column name is taken literally.
        assert!(
            sql.contains(
                "SELECT setval(pg_get_serial_sequence('\"Sales Data\".\"Category\"', 'ID'), \
                 COALESCE((SELECT max(\"ID\") FROM \"Sales Data\".\"Category\"), 1), \
                 (SELECT max(\"ID\") FROM \"Sales Data\".\"Category\") IS NOT NULL);"
            ),
            "{sql}"
        );
        assert!(sql.contains("UPDATE \"Sales Data\".\"Category\" AS x SET \"ID\" = m.tmp_val"));
        assert!(s.resyncs_sequence);
        let off = script(
            &t,
            &e,
            ScriptOptions {
                resync_sequence: false,
            },
        );
        assert!(
            !off.render(&t, &e, &RemapHeader::default())
                .contains("setval")
        );
        t.sequence = None;
        assert!(
            !script(
                &t,
                &e,
                ScriptOptions {
                    resync_sequence: true
                }
            )
            .resyncs_sequence
        );
    }

    #[test]
    fn check_constraints_choose_positive_temporaries() {
        let mut t = target(&[3, 4]);
        assert_eq!(TmpStrategy::default_for(&t), TmpStrategy::BelowMin);
        t.columns[0].checks = vec!["category_id_check".into()];
        assert_eq!(TmpStrategy::default_for(&t), TmpStrategy::AboveMax);
        let w = warnings(&t, 0, TmpStrategy::AboveMax, false);
        assert_eq!(w[0].severity, Severity::Blocker);
        assert!(w.iter().any(|w| w.title.contains("CHECK")));
        assert!(w.iter().any(|w| w.title == "Sequence not resynced"));
    }
}
