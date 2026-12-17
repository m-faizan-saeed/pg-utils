//! Cascade delete ("dependency purge") model: the incoming foreign-key graph
//! of a root table, the user's per-edge choices, and the resulting plan.
//!
//! Rows are identified by a *row key*: the primary key, else a unique index
//! whose columns are all `NOT NULL`, else the physical row address `ctid`
//! (valid only inside one transaction, see [`RowKey::Ctid`]).

use std::collections::BTreeMap;
use std::time::Duration;

use crate::sql::ident::{qualified, quote_ident};

/// `pg_constraint.confdeltype`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FkAction {
    NoAction,
    Restrict,
    Cascade,
    SetNull,
    SetDefault,
}

impl FkAction {
    pub fn from_code(code: char) -> Self {
        match code {
            'r' => Self::Restrict,
            'c' => Self::Cascade,
            'n' => Self::SetNull,
            'd' => Self::SetDefault,
            _ => Self::NoAction,
        }
    }

    pub fn sql(self) -> &'static str {
        match self {
            Self::NoAction => "NO ACTION",
            Self::Restrict => "RESTRICT",
            Self::Cascade => "CASCADE",
            Self::SetNull => "SET NULL",
            Self::SetDefault => "SET DEFAULT",
        }
    }

    /// Short badge for the dependency tree (`None` for the plain default).
    pub fn badge(self) -> Option<&'static str> {
        match self {
            Self::NoAction => None,
            Self::Restrict => Some("RESTRICT"),
            Self::Cascade => Some("DB CASCADE"),
            Self::SetNull => Some("DB SET NULL"),
            Self::SetDefault => Some("DB SET DEFAULT"),
        }
    }
}

/// A key column with its type as `format_type()` spells it, plus a
/// `COLLATE` clause when the column's collation isn't its type's default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyColumn {
    pub name: String,
    pub sql_type: String,
}

/// How rows of a table are identified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowKey {
    Primary(Vec<KeyColumn>),
    /// A unique index over `NOT NULL` columns (no primary key).
    Unique {
        index: String,
        columns: Vec<KeyColumn>,
    },
    /// No usable key: the physical address. Stable within the purge
    /// transaction, meaningless in a script saved and run later.
    Ctid,
}

impl RowKey {
    pub fn columns(&self) -> &[KeyColumn] {
        match self {
            Self::Primary(c) | Self::Unique { columns: c, .. } => c,
            Self::Ctid => &[],
        }
    }

    pub fn is_ctid(&self) -> bool {
        matches!(self, Self::Ctid)
    }

    /// Column names on the live table (`ctid` for [`RowKey::Ctid`]).
    pub fn live_names(&self) -> Vec<String> {
        match self {
            Self::Ctid => vec!["ctid".into()],
            other => other.columns().iter().map(|c| c.name.clone()).collect(),
        }
    }

    /// Column names in the staging table (`ctid` is a reserved system
    /// column name, so it is stored as `_ctid`).
    pub fn staged_names(&self) -> Vec<String> {
        match self {
            Self::Ctid => vec!["_ctid".into()],
            other => other.columns().iter().map(|c| c.name.clone()).collect(),
        }
    }

    /// Column definitions for the staging table.
    pub fn staged_types(&self) -> Vec<String> {
        match self {
            Self::Ctid => vec!["tid".into()],
            other => other.columns().iter().map(|c| c.sql_type.clone()).collect(),
        }
    }

    pub fn describe(&self) -> String {
        let names = |c: &[KeyColumn]| {
            c.iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        match self {
            Self::Primary(c) => format!("primary key ({})", names(c)),
            Self::Unique { index, columns } => format!("unique index {index} ({})", names(columns)),
            Self::Ctid => "no primary key: rows identified by ctid".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableNode {
    pub oid: u32,
    pub schema: String,
    pub name: String,
    pub key: RowKey,
    /// User triggers that fire on `DELETE` / `UPDATE` (enabled ones).
    pub delete_triggers: Vec<String>,
    pub update_triggers: Vec<String>,
    /// Row-level security is enabled: the preview only sees visible rows.
    pub row_security: bool,
    /// `pg_class.reltuples` (-1 when never analyzed).
    pub row_estimate: i64,
    /// Distance from the root in foreign-key hops (root = 0).
    pub depth: usize,
}

impl TableNode {
    /// `schema.name`, quoted as needed.
    pub fn qualified(&self) -> String {
        qualified(&self.schema, &self.name)
    }

    /// `schema.name` for display.
    pub fn display(&self) -> String {
        format!("{}.{}", self.schema, self.name)
    }
}

/// An incoming foreign key: rows of `child` reference rows of `parent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FkEdge {
    pub name: String,
    pub child: usize,
    pub parent: usize,
    /// Referencing columns, in constraint order.
    pub child_columns: Vec<String>,
    /// Referenced columns, matched position by position.
    pub parent_columns: Vec<String>,
    pub on_delete: FkAction,
    /// `ON DELETE SET NULL (cols)` / `SET DEFAULT (cols)` column list
    /// (PostgreSQL 15+); empty means all referencing columns.
    pub set_columns: Vec<String>,
    /// Every referencing column accepts `NULL`.
    pub nullable: bool,
    pub deferrable: bool,
    pub initially_deferred: bool,
    /// The child has a valid, non-partial index whose leading columns are
    /// exactly the referencing columns.
    pub indexed: bool,
}

impl FkEdge {
    pub fn is_self_reference(&self) -> bool {
        self.child == self.parent
    }

    /// Stable identity for per-edge overrides: `schema.table.constraint`.
    pub fn key(&self, graph: &FkGraph) -> String {
        let c = &graph.nodes[self.child];
        format!("{}.{}.{}", c.schema, c.name, self.name)
    }

    /// `child.col -> parent.col` for tooltips.
    pub fn mapping(&self, graph: &FkGraph) -> String {
        let child = &graph.nodes[self.child].name;
        let parent = &graph.nodes[self.parent].name;
        let side = |table: &str, cols: &[String]| {
            if cols.len() == 1 {
                format!("{table}.{}", cols[0])
            } else {
                format!("{table}.({})", cols.join(", "))
            }
        };
        format!(
            "{} -> {}",
            side(child, &self.child_columns),
            side(parent, &self.parent_columns)
        )
    }

    /// Columns an explicit `SET NULL` / `SET DEFAULT` step writes.
    pub fn columns_to_set(&self, action: DeleteAction) -> &[String] {
        let db_action = matches!(
            (action, self.on_delete),
            (DeleteAction::SetNull, FkAction::SetNull)
                | (DeleteAction::SetDefault, FkAction::SetDefault)
        );
        if db_action && !self.set_columns.is_empty() {
            &self.set_columns
        } else {
            &self.child_columns
        }
    }

    /// Qualified constraint name for `SET CONSTRAINTS`.
    pub fn qualified_name(&self, graph: &FkGraph) -> String {
        format!(
            "{}.{}",
            quote_ident(&graph.nodes[self.child].schema),
            quote_ident(&self.name)
        )
    }
}

/// The root table plus every table that (transitively) references it.
/// Node 0 is the root.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FkGraph {
    pub nodes: Vec<TableNode>,
    pub edges: Vec<FkEdge>,
}

impl FkGraph {
    pub const ROOT: usize = 0;

    pub fn root(&self) -> &TableNode {
        &self.nodes[Self::ROOT]
    }

    /// Edges whose parent is `node` (its incoming foreign keys).
    pub fn child_edges(&self, node: usize) -> impl Iterator<Item = (usize, &FkEdge)> {
        self.edges
            .iter()
            .enumerate()
            .filter(move |(_, e)| e.parent == node)
    }

    /// Edges whose child is `node` (its outgoing foreign keys in the graph).
    pub fn parent_edges(&self, node: usize) -> impl Iterator<Item = (usize, &FkEdge)> {
        self.edges
            .iter()
            .enumerate()
            .filter(move |(_, e)| e.child == node)
    }
}

/// The user's choice for one foreign key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeOverride {
    /// Delete the referencing rows (and, in turn, their dependents).
    Delete,
    /// Keep the referencing rows; set the foreign-key columns to `NULL`.
    SetNull,
}

/// Per-edge overrides keyed by [`FkEdge::key`].
pub type Overrides = BTreeMap<String, EdgeOverride>;

/// What happens to the rows referencing a deleted parent row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteAction {
    Delete,
    /// `UPDATE ... SET fk = NULL` (a detach, or the FK's own `SET NULL`).
    SetNull,
    /// `UPDATE ... SET fk = DEFAULT` (the FK's own `SET DEFAULT`).
    SetDefault,
}

/// Why an `UPDATE` step exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateReason {
    /// The user chose "Set FK to NULL (Detach)".
    Detach,
    /// The constraint is `ON DELETE SET NULL`; done explicitly.
    DbSetNull,
    /// The constraint is `ON DELETE SET DEFAULT`; done explicitly.
    DbSetDefault,
    /// Rows that are deleted anyway, nulled first to break an FK cycle.
    CycleBreak,
}

/// One executed step, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PurgeStep {
    /// `SET CONSTRAINTS <edge> DEFERRED` to break a cycle.
    Defer {
        edge: usize,
    },
    Update {
        edge: usize,
        reason: UpdateReason,
    },
    Delete {
        node: usize,
    },
}

/// How a node's staging table is filled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageUnit {
    /// From its parents' staging tables (or the seed, for the root).
    Plain(usize),
    /// Plus a `WITH RECURSIVE` walk of its one self-reference.
    Recursive { node: usize, edge: usize },
    /// Tables in a foreign-key cycle: filled from outside parents, then a
    /// fixed-point loop over the edges inside the cycle.
    Loop(Vec<usize>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Info,
    Warning,
    Blocker,
}

impl Severity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Info => "Info",
            Self::Warning => "Warning",
            Self::Blocker => "Blocker",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafetyWarning {
    pub severity: Severity,
    pub title: String,
    pub detail: String,
}

impl SafetyWarning {
    pub fn new(severity: Severity, title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            severity,
            title: title.into(),
            detail: detail.into(),
        }
    }
}

/// What a purge would do, independent of the actual root rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurgePlan {
    /// Effective action per edge.
    pub actions: Vec<DeleteAction>,
    /// Per node: rows of this table are deleted (it has a staging table).
    pub deleted: Vec<bool>,
    /// Per node: in a foreign-key cycle with other tables.
    pub in_cycle: Vec<bool>,
    /// Per node: reached through more than one foreign key.
    pub shared: Vec<bool>,
    /// Staging order, parents first.
    pub stages: Vec<StageUnit>,
    /// Steps in execution order: defers, updates, then deletes leaf to root.
    pub steps: Vec<PurgeStep>,
    pub warnings: Vec<SafetyWarning>,
}

impl PurgePlan {
    pub fn has_blockers(&self) -> bool {
        self.warnings
            .iter()
            .any(|w| w.severity == Severity::Blocker)
    }

    /// Edges that matter: their parent's rows are deleted.
    pub fn affected_edge(&self, graph: &FkGraph, edge: usize) -> bool {
        self.deleted[graph.edges[edge].parent]
    }

    /// Position of the detach / `SET NULL` / `SET DEFAULT` step for
    /// `edge` (not a cycle break), if any.
    pub fn detach_step(&self, edge: usize) -> Option<usize> {
        self.steps.iter().position(|s| {
            matches!(s, PurgeStep::Update { edge: e, reason } if *e == edge
                && *reason != UpdateReason::CycleBreak)
        })
    }
}

/// Values of a root row's key, as `::text` renders them (valid input for
/// the column types, so they can be sent back as literals).
pub type RootKey = Vec<String>;

/// Previewed row counts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Impact {
    /// Rows to delete, per node.
    pub deleted: Vec<u64>,
    /// Rows changed by each [`PurgePlan::steps`] entry that is an `UPDATE`
    /// (0 for the other steps).
    pub updated: Vec<u64>,
    pub elapsed: Duration,
}

impl Impact {
    pub fn total_deleted(&self) -> u64 {
        self.deleted.iter().sum()
    }

    pub fn total_updated(&self) -> u64 {
        self.updated.iter().sum()
    }

    /// Previewed rows of step `step` (`None` for a `SET CONSTRAINTS`).
    pub fn step_rows(&self, plan: &PurgePlan, step: usize) -> Option<u64> {
        match plan.steps.get(step)? {
            PurgeStep::Delete { node } => self.deleted.get(*node).copied(),
            PurgeStep::Update { .. } => self.updated.get(step).copied(),
            PurgeStep::Defer { .. } => None,
        }
    }

    /// Rows `edge`'s detach step changes (0 without one).
    pub fn detached(&self, plan: &PurgePlan, edge: usize) -> u64 {
        plan.detach_step(edge)
            .and_then(|s| self.updated.get(s).copied())
            .unwrap_or(0)
    }

    /// Tables with at least one row deleted or updated.
    pub fn tables_affected(&self, graph: &FkGraph, plan: &PurgePlan) -> usize {
        (0..graph.nodes.len())
            .filter(|&n| {
                self.deleted.get(n).copied().unwrap_or(0) > 0
                    || plan.steps.iter().enumerate().any(|(i, s)| {
                        matches!(s, PurgeStep::Update { edge, .. } if graph.edges[*edge].child == n)
                            && self.updated.get(i).copied().unwrap_or(0) > 0
                    })
            })
            .count()
    }
}

/// Result of one statement of a dry run or execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementOutcome {
    pub label: String,
    /// Index into [`PurgePlan::steps`] for update/delete statements.
    pub step: Option<usize>,
    pub rows: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DryRunResult {
    /// `false` for a dry run (rolled back).
    pub committed: bool,
    pub statements: Vec<StatementOutcome>,
    /// The error that stopped the run, with the failing statement.
    pub error: Option<String>,
    pub elapsed: Duration,
}

impl DryRunResult {
    /// Rows affected by `step`, if its statement ran.
    pub fn step_rows(&self, step: usize) -> Option<u64> {
        self.statements
            .iter()
            .find(|s| s.step == Some(step))
            .map(|s| s.rows)
    }
}
