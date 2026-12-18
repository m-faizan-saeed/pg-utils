//! Cascade delete / dependency purge.
//!
//! 1. Pick a root table, a `WHERE` condition and a row limit, then
//!    *Scan & Preview*: the incoming foreign-key graph is read from the
//!    catalog and the affected rows are counted in a read-only transaction
//!    that is always rolled back (see `db::fk_graph`).
//! 2. Review the dependency tree or the deletion order, page through the
//!    affected rows of any table, untick root rows to keep them and choose,
//!    per nullable foreign key, between deleting the referencing rows and
//!    detaching them (`SET NULL`). *Recalculate Impact* recounts.
//! 3. Read the safety warnings, copy or save the script, back up every
//!    affected row, dry run (always rolled back) and finally execute after a
//!    high-friction confirmation. An executed preview is stale and cannot run
//!    a second time.
//!
//! Every database call runs on its own pooled session, so scans, row pages
//! and backups never block each other or the rest of the workbench.

use std::any::Any;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Instant;

use egui::collapsing_header::CollapsingState;
use egui::text::LayoutJob;
use egui::{
    Align, Color32, CornerRadius, FontId, Frame, Id, Key, Layout, Margin, Modifiers, RichText,
    ScrollArea, Stroke, TextEdit, Ui,
};

use super::{
    AMBER, AppContext, ConnectionChange, GREEN, RED, SaveFile, TabBadge, TabId, ToolKind, ToolTab,
    chip, error_frame,
};
use crate::db::fk_graph::{
    BackupData, BackupFormat, PurgeOp, PurgeRequest, PurgeResponse, RowsPage, ScanResult, Selection,
};
use crate::db::{DbCommand, DbEvent};
use crate::model::TableSummary;
use crate::model::purge::{
    DeleteAction, DryRunResult, EdgeOverride, FkAction, FkGraph, Impact, Overrides, PurgePlan,
    PurgeStep, RootKey, SafetyWarning, Severity, UpdateReason,
};
use crate::query::export;
use crate::sql::purge_generator::{
    self as generator, DEFAULT_LARGE_DELETE, DEFAULT_ROOT_LIMIT, MAX_ROOT_ROWS, PurgeScript,
    ScriptHeader,
};
use crate::sql::purge_restore::RestoreHeader;
use crate::ui::highlight::highlight_sql;
use crate::ui::tabs::column_reorder::fmt_duration;
use crate::ui::widgets::DataTable;

const BLUE: Color32 = Color32::from_rgb(0x4a, 0x90, 0xe2);
const PURPLE: Color32 = Color32::from_rgb(0xa0, 0x70, 0xe0);
const GREY: Color32 = Color32::from_rgb(0x90, 0x90, 0x98);
const DANGER: Color32 = Color32::from_rgb(0xb0, 0x30, 0x30);
const PAGE_SIZES: [usize; 2] = [250, 500];
/// Tables listed in the root-table picker at once.
const PICKER_LIMIT: usize = 300;
/// Longest script text shown in the SQL view (Copy / Save have all of it).
const MAX_SCRIPT_SHOWN: usize = 400_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExportFormat {
    Csv,
    Json,
}

/// Which page of which table the inspector shows.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RowsKey {
    /// Request id of the scan the rows belong to.
    scan: u64,
    node: usize,
    /// The root rows themselves, with checkboxes.
    root_select: bool,
    offset: usize,
    page_size: usize,
    /// [`Calculated::version`] for affected rows (0 for root selection).
    version: u64,
}

/// What a pending request is for.
enum Job {
    Scan {
        root: TableSummary,
        filter: String,
        limit: usize,
        overrides: Overrides,
    },
    Impact {
        version: u64,
        selection: Selection,
        plan: Arc<PurgePlan>,
    },
    Rows(RowsKey),
    Export {
        format: ExportFormat,
        stem: String,
    },
    Backup,
    DryRun {
        version: u64,
        plan: Arc<PurgePlan>,
        impact: Impact,
    },
    Execute {
        plan: Arc<PurgePlan>,
        impact: Impact,
    },
}

impl Job {
    fn describe(&self) -> &'static str {
        match self {
            Self::Scan { .. } => "Scanning",
            Self::Impact { .. } => "Recalculating impact",
            Self::Rows(_) => "Loading rows",
            Self::Export { .. } => "Exporting rows",
            Self::Backup => "Collecting the backup",
            Self::DryRun { .. } => "Dry run",
            Self::Execute { .. } => "Executing purge",
        }
    }
}

struct Pending {
    request: u64,
    job: Job,
    started: Instant,
    cancelled: bool,
}

/// The last impact calculation and what it was calculated for.
struct Calculated {
    version: u64,
    selection: Selection,
    plan: Arc<PurgePlan>,
    impact: Impact,
}

impl Calculated {
    fn deleted(&self, node: usize) -> u64 {
        self.impact.deleted.get(node).copied().unwrap_or(0)
    }

    /// Rows of `node` changed by detach / `SET NULL` / `SET DEFAULT` steps.
    fn updated_rows(&self, graph: &FkGraph, node: usize) -> u64 {
        self.plan
            .steps
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                matches!(s, PurgeStep::Update { edge, reason }
                    if graph.edges[*edge].child == node && *reason != UpdateReason::CycleBreak)
            })
            .map(|(i, _)| self.impact.updated.get(i).copied().unwrap_or(0))
            .sum()
    }
}

/// A dry run or the real purge, with what was previewed for it.
struct RunView {
    version: u64,
    plan: Arc<PurgePlan>,
    impact: Impact,
    result: Result<DryRunResult, String>,
}

struct ScriptCache {
    version: u64,
    fresh: bool,
    script: Arc<PurgeScript>,
    text: String,
    /// (dark mode, highlighted text)
    highlighted: Option<(bool, LayoutJob)>,
}

struct RowsView {
    key: RowsKey,
    table: DataTable,
    keys: Vec<RootKey>,
}

/// A completed scan and everything derived from it.
struct Scanned {
    /// Request id of the scan.
    id: u64,
    graph: Arc<FkGraph>,
    filter: String,
    limit: usize,
    all_keys: Arc<Vec<RootKey>>,
    truncated: bool,
    /// Root rows the user unticked.
    excluded: HashSet<RootKey>,
    /// Plan for the current overrides.
    plan: Arc<PurgePlan>,
    /// Bumped whenever the overrides or the row selection change.
    version: u64,
    calc: Calculated,
    script: Option<ScriptCache>,
    dry_run: Option<RunView>,
    executed: Option<RunView>,
}

impl Scanned {
    /// The counts match the current choices.
    fn fresh(&self) -> bool {
        self.calc.version == self.version
    }

    fn selected_keys(&self) -> Vec<RootKey> {
        self.all_keys
            .iter()
            .filter(|k| !self.excluded.contains(*k))
            .cloned()
            .collect()
    }

    fn selected_count(&self) -> usize {
        self.all_keys.len() - self.excluded.len()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeftView {
    Tree,
    Order,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Drawer {
    Warnings,
    Sql,
    DryRun,
    Results,
}

enum DrawerAction {
    CopySql,
    SaveSql,
    Backup(BackupFormat),
    DryRun,
    Confirm,
}

/// State of the "Execute Purge" confirmation dialog.
#[derive(Default)]
struct Confirm {
    acknowledged: bool,
    typed: String,
}

pub struct CascadeDeleteTab {
    id: TabId,
    /// For saving files from database events.
    ctx: Option<egui::Context>,
    root: Option<TableSummary>,
    table_search: String,
    filter: String,
    limit: usize,
    allow_unfiltered: bool,
    large_threshold: u64,
    overrides: Overrides,
    pending: Vec<Pending>,
    error: Option<String>,
    scan: Option<Scanned>,
    left_view: LeftView,
    hide_empty: bool,
    /// Table shown in the inspector.
    node: usize,
    root_select: bool,
    page_size: usize,
    offset: usize,
    rows: Option<RowsView>,
    rows_error: Option<(RowsKey, String)>,
    drawer: Drawer,
    confirm: Option<Confirm>,
    filter_job: Option<(u64, LayoutJob)>,
}

impl CascadeDeleteTab {
    pub fn new(id: TabId) -> Self {
        Self {
            id,
            ctx: None,
            root: None,
            table_search: String::new(),
            filter: String::new(),
            limit: DEFAULT_ROOT_LIMIT,
            allow_unfiltered: false,
            large_threshold: DEFAULT_LARGE_DELETE,
            overrides: Overrides::new(),
            pending: Vec::new(),
            error: None,
            scan: None,
            left_view: LeftView::Tree,
            hide_empty: false,
            node: FkGraph::ROOT,
            root_select: true,
            page_size: PAGE_SIZES[0],
            offset: 0,
            rows: None,
            rows_error: None,
            drawer: Drawer::Warnings,
            confirm: None,
            filter_job: None,
        }
    }

    /// Start with `table` as the root table (sidebar "Cascade delete").
    pub fn preselect(&mut self, table: TableSummary) {
        self.set_root(table);
    }

    fn set_root(&mut self, table: TableSummary) {
        if self.root.as_ref() == Some(&table) {
            return;
        }
        self.root = Some(table);
        self.overrides.clear();
        self.clear_scan();
        self.error = None;
    }

    fn clear_scan(&mut self) {
        self.scan = None;
        self.rows = None;
        self.rows_error = None;
        self.node = FkGraph::ROOT;
        self.offset = 0;
        self.root_select = true;
        self.confirm = None;
    }

    // ---- requests -------------------------------------------------------------

    fn send(&mut self, app: &mut AppContext, op: PurgeOp, job: Job) {
        let request = app.next_id();
        app.db.send(DbCommand::Purge(Box::new(PurgeRequest {
            tab: self.id,
            request,
            op,
        })));
        self.pending.push(Pending {
            request,
            job,
            started: Instant::now(),
            cancelled: false,
        });
    }

    fn has_pending(&self, f: impl Fn(&Job) -> bool) -> bool {
        self.pending.iter().any(|p| f(&p.job))
    }

    /// The running scan or impact recalculation.
    fn scanning(&self) -> Option<&Pending> {
        self.pending
            .iter()
            .find(|p| matches!(p.job, Job::Scan { .. } | Job::Impact { .. }))
    }

    /// The root table can't change while a scan or script is running.
    fn root_locked(&self) -> bool {
        self.scanning().is_some() || self.running_script()
    }

    fn running_script(&self) -> bool {
        self.has_pending(|j| matches!(j, Job::DryRun { .. } | Job::Execute { .. }))
    }

    fn cancel_all(&mut self, app: &mut AppContext) {
        for p in &mut self.pending {
            if !p.cancelled {
                app.db.cancel_query(p.request);
                p.cancelled = true;
            }
        }
        if !self.pending.is_empty() {
            app.status = "Cancel requested".into();
        }
    }

    /// Why Scan & Preview is not possible, if it isn't.
    fn scan_problem(&self, app: &AppContext) -> Option<String> {
        if app.connected().is_none() {
            return Some("Connect to a database first.".into());
        }
        if self.root.is_none() {
            return Some("Pick the root table whose rows you want to delete.".into());
        }
        if self.filter.trim().is_empty() && !self.allow_unfiltered {
            return Some(
                "Enter a WHERE condition, or tick \"Allow unfiltered\" to scan the whole table."
                    .into(),
            );
        }
        generator::validate_filter(&self.filter)
            .err()
            .map(|e| format!("WHERE condition: {e}"))
    }

    fn start_scan(&mut self, app: &mut AppContext) {
        if self.scan_problem(app).is_some() || self.scanning().is_some() || self.running_script() {
            return;
        }
        let Some(root) = self.root.clone() else {
            return;
        };
        let filter = self.filter.trim().to_owned();
        let limit = self.limit.clamp(1, MAX_ROOT_ROWS);
        let op = PurgeOp::Scan {
            schema: root.schema.clone(),
            table: root.name.clone(),
            filter: filter.clone(),
            limit,
            overrides: self.overrides.clone(),
        };
        self.error = None;
        app.status = format!("Scanning {}.{}…", root.schema, root.name);
        let overrides = self.overrides.clone();
        self.send(
            app,
            op,
            Job::Scan {
                root,
                filter,
                limit,
                overrides,
            },
        );
    }

    fn current_selection(&self) -> Option<Selection> {
        let s = self.scan.as_ref()?;
        Some(Selection {
            graph: s.graph.clone(),
            overrides: self.overrides.clone(),
            keys: Arc::new(s.selected_keys()),
        })
    }

    fn recalculate(&mut self, app: &mut AppContext) {
        if self.scanning().is_some() || app.connected().is_none() {
            return;
        }
        let Some(s) = &self.scan else { return };
        if s.executed.is_some() {
            return;
        }
        let (version, plan) = (s.version, s.plan.clone());
        let Some(selection) = self.current_selection() else {
            return;
        };
        let job = Job::Impact {
            version,
            selection: selection.clone(),
            plan,
        };
        self.send(app, PurgeOp::Impact(selection), job);
        app.status = "Recalculating impact…".into();
    }

    /// Recompute the plan after the overrides changed.
    fn replan(&mut self) {
        if let Some(s) = &mut self.scan {
            s.plan = Arc::new(generator::plan(&s.graph, &self.overrides));
            s.version += 1;
        }
    }

    fn set_override(&mut self, edge: usize, choice: EdgeOverride) {
        let Some(s) = &self.scan else { return };
        let Some(e) = s.graph.edges.get(edge) else {
            return;
        };
        let default = match e.on_delete {
            FkAction::SetNull => Some(EdgeOverride::SetNull),
            FkAction::SetDefault => None,
            _ => Some(EdgeOverride::Delete),
        };
        let key = e.key(&s.graph);
        if default == Some(choice) {
            self.overrides.remove(&key);
        } else {
            self.overrides.insert(key, choice);
        }
        self.replan();
    }

    fn select_node(&mut self, node: usize) {
        if node != self.node {
            self.node = node;
            self.offset = 0;
        }
    }

    /// Tick or untick every scanned root row.
    fn set_all_checked(&mut self, on: bool) {
        let Some(s) = &mut self.scan else { return };
        let before = s.excluded.len();
        if on {
            s.excluded.clear();
        } else {
            s.excluded = s.all_keys.iter().cloned().collect();
        }
        if s.excluded.len() != before {
            s.version += 1;
        }
        self.refresh_checks();
    }

    /// Make the visible checkboxes follow the selection.
    fn refresh_checks(&mut self) {
        let (Some(s), Some(r)) = (&self.scan, &mut self.rows) else {
            return;
        };
        if let Some(checks) = &mut r.table.checks {
            for (c, k) in checks.iter_mut().zip(&r.keys) {
                *c = !s.excluded.contains(k);
            }
        }
    }

    /// Apply checkbox clicks in the root-row table.
    fn sync_checks(&mut self) {
        let (Some(s), Some(r)) = (&mut self.scan, &mut self.rows) else {
            return;
        };
        if !r.table.checks_changed {
            return;
        }
        r.table.checks_changed = false;
        if s.executed.is_some() {
            return;
        }
        let Some(checks) = &r.table.checks else {
            return;
        };
        for (key, &on) in r.keys.iter().zip(checks) {
            if on {
                s.excluded.remove(key);
            } else {
                s.excluded.insert(key.clone());
            }
        }
        s.version += 1;
    }

    fn desired_rows(&self) -> Option<RowsKey> {
        let s = self.scan.as_ref()?;
        let root_select = self.root_select && self.node == FkGraph::ROOT;
        Some(RowsKey {
            scan: s.id,
            node: self.node,
            root_select,
            offset: self.offset,
            page_size: self.page_size,
            version: if root_select { 0 } else { s.calc.version },
        })
    }

    /// Request the inspector's page unless it is loaded or loading.
    fn ensure_rows(&mut self, app: &mut AppContext) {
        let Some(key) = self.desired_rows() else {
            return;
        };
        if app.connected().is_none()
            || self.rows.as_ref().is_some_and(|r| r.key == key)
            || self.rows_error.as_ref().is_some_and(|(k, _)| *k == key)
            || self.has_pending(|j| matches!(j, Job::Rows(k) if *k == key))
        {
            return;
        }
        let Some(s) = &self.scan else { return };
        let selection = if key.root_select {
            Selection {
                graph: s.graph.clone(),
                overrides: s.calc.selection.overrides.clone(),
                keys: s.all_keys.clone(),
            }
        } else {
            s.calc.selection.clone()
        };
        let op = PurgeOp::Rows {
            selection,
            node: key.node,
            root_rows: key.root_select,
            offset: key.offset,
            limit: Some(key.page_size),
        };
        self.send(app, op, Job::Rows(key));
    }

    fn build_rows(&self, key: RowsKey, page: RowsPage, run: u64) -> Option<RowsView> {
        let s = self.scan.as_ref()?;
        let graph = &s.graph;
        let plan = &s.calc.plan;
        let fk_columns: Vec<&str> = graph
            .edges
            .iter()
            .enumerate()
            .filter(|(i, e)| e.child == key.node && plan.affected_edge(graph, *i))
            .flat_map(|(_, e)| e.child_columns.iter().map(String::as_str))
            .collect();
        let highlight: Vec<usize> = page
            .output
            .columns
            .iter()
            .enumerate()
            .skip(1)
            .filter(|(_, c)| fk_columns.contains(&c.name.as_str()))
            .map(|(i, _)| i)
            .collect();
        let mut table = DataTable::new(page.output, run).with_highlight(
            &highlight,
            "Foreign-key column referencing a table whose rows are deleted",
        );
        table.row_offset = key.offset;
        if key.root_select {
            let checks = page.keys.iter().map(|k| !s.excluded.contains(k)).collect();
            table = table.with_checks(checks, "Purge");
        }
        Some(RowsView {
            key,
            table,
            keys: page.keys,
        })
    }

    fn export_rows(&mut self, app: &mut AppContext, format: ExportFormat) {
        let Some(key) = self.desired_rows() else {
            return;
        };
        let Some(s) = &self.scan else { return };
        let node = &s.graph.nodes[key.node];
        let selection = if key.root_select {
            Selection {
                graph: s.graph.clone(),
                overrides: s.calc.selection.overrides.clone(),
                keys: Arc::new(s.selected_keys()),
            }
        } else {
            s.calc.selection.clone()
        };
        let stem = format!(
            "{}_{}",
            file_stem(&node.display()),
            if key.root_select {
                "selected"
            } else {
                "affected"
            }
        );
        let op = PurgeOp::Rows {
            selection,
            node: key.node,
            root_rows: key.root_select,
            offset: 0,
            limit: None,
        };
        self.send(app, op, Job::Export { format, stem });
    }

    fn backup(&mut self, app: &mut AppContext, format: BackupFormat) {
        let Some(s) = &self.scan else { return };
        if !s.fresh() {
            return;
        }
        let header = RestoreHeader {
            database: database_label(app),
            filter: s.filter.clone(),
            captured: jiff::Zoned::now()
                .strftime("%Y-%m-%d %H:%M:%S %Z")
                .to_string(),
        };
        let op = PurgeOp::Backup {
            selection: s.calc.selection.clone(),
            format,
            header,
        };
        self.send(app, op, Job::Backup);
        app.toasts
            .info("Collecting every affected row for the backup…");
    }

    /// (Re)build the script for the current choices if they changed.
    fn ensure_script(&mut self, app: &AppContext) {
        let Some(s) = &mut self.scan else { return };
        let fresh = s.fresh();
        if s.script
            .as_ref()
            .is_some_and(|c| c.version == s.version && c.fresh == fresh)
        {
            return;
        }
        let keys = s.selected_keys();
        let script = generator::script(&s.graph, &s.plan, &keys);
        let header = ScriptHeader {
            database: database_label(app),
            filter: s.filter.clone(),
            impact: fresh.then(|| s.calc.impact.clone()),
        };
        let text = script.render(&s.graph, &s.plan, &keys, &header);
        s.script = Some(ScriptCache {
            version: s.version,
            fresh,
            script: Arc::new(script),
            text,
            highlighted: None,
        });
    }

    /// Why a dry run (`real: false`) or the purge cannot run now.
    fn run_blocker(&self, app: &AppContext, real: bool) -> Option<String> {
        let Some(s) = &self.scan else {
            return Some("Scan first".into());
        };
        let why = if app.connected().is_none() {
            "Not connected"
        } else if s.executed.is_some() {
            "This preview was already executed: scan again before purging more rows"
        } else if self.scanning().is_some() {
            "Wait for the scan to finish"
        } else if self.running_script() {
            "A dry run or purge is already running"
        } else if !s.fresh() {
            "The row selection or the foreign-key choices changed: press Recalculate Impact first"
        } else if s.selected_count() == 0 {
            "No root rows are selected"
        } else if real && s.plan.has_blockers() {
            "Resolve the blockers listed in the Safety panel first"
        } else {
            return None;
        };
        Some(why.into())
    }

    fn dry_run(&mut self, app: &mut AppContext) {
        if self.run_blocker(app, false).is_some() {
            return;
        }
        self.ensure_script(app);
        let Some(s) = &self.scan else { return };
        let Some(c) = &s.script else { return };
        let op = PurgeOp::Run {
            graph: s.graph.clone(),
            plan: s.plan.clone(),
            script: c.script.clone(),
            commit: false,
        };
        let job = Job::DryRun {
            version: s.version,
            plan: s.plan.clone(),
            impact: s.calc.impact.clone(),
        };
        self.send(app, op, job);
        self.drawer = Drawer::DryRun;
        app.status = "Dry run (will be rolled back)…".into();
    }

    fn execute(&mut self, app: &mut AppContext) {
        if self.run_blocker(app, true).is_some() {
            return;
        }
        self.ensure_script(app);
        let Some(s) = &self.scan else { return };
        let Some(c) = &s.script else { return };
        let op = PurgeOp::Run {
            graph: s.graph.clone(),
            plan: s.plan.clone(),
            script: c.script.clone(),
            commit: true,
        };
        let job = Job::Execute {
            plan: s.plan.clone(),
            impact: s.calc.impact.clone(),
        };
        self.send(app, op, job);
        app.status = "Executing purge…".into();
    }

    // ---- responses ------------------------------------------------------------

    fn finish(
        &mut self,
        pending: Pending,
        result: Result<PurgeResponse, String>,
        app: &mut AppContext,
    ) {
        let request = pending.request;
        match pending.job {
            Job::Scan {
                root,
                filter,
                limit,
                overrides,
            } => {
                if self.root.as_ref() != Some(&root) {
                    return;
                }
                match result {
                    Ok(PurgeResponse::Scanned(r)) => {
                        self.scanned(request, *r, filter, limit, overrides, app);
                    }
                    Ok(_) => {}
                    Err(e) => {
                        app.status = format!("Scan of {}.{} failed", root.schema, root.name);
                        self.error = Some(e);
                    }
                }
            }
            Job::Impact {
                version,
                selection,
                plan,
            } => match result {
                Ok(PurgeResponse::Impact(impact)) => {
                    if let Some(s) = &mut self.scan
                        && Arc::ptr_eq(&s.graph, &selection.graph)
                        && version >= s.calc.version
                    {
                        app.status = format!(
                            "Impact recalculated: {} row(s) to delete, {} to update",
                            impact.total_deleted(),
                            impact.total_updated()
                        );
                        s.calc = Calculated {
                            version,
                            selection,
                            plan,
                            impact,
                        };
                        self.error = None;
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    app.status = "Recalculating the impact failed".into();
                    self.error = Some(e);
                }
            },
            Job::Rows(key) => {
                if self.desired_rows().as_ref() != Some(&key) {
                    return;
                }
                match result {
                    Ok(PurgeResponse::Rows(page)) => {
                        self.rows_error = None;
                        self.rows = self.build_rows(key, *page, request);
                    }
                    Ok(_) => {}
                    Err(e) => self.rows_error = Some((key, e)),
                }
            }
            Job::Export { format, stem } => match result {
                Ok(PurgeResponse::Rows(page)) => self.save_export(app, format, &stem, &page),
                Ok(_) => {}
                Err(e) => app.toasts.error(format!("Export failed: {e}")),
            },
            Job::Backup => match result {
                Ok(PurgeResponse::Backup(data)) => self.save_backup(app, data),
                Ok(_) => {}
                Err(e) => app.toasts.error(format!("Backup failed: {e}")),
            },
            Job::DryRun {
                version,
                plan,
                impact,
            } => {
                let result = ran(result);
                app.status = match &result {
                    Ok(r) if r.error.is_none() => "Dry run succeeded (rolled back)".into(),
                    _ => "Dry run failed (rolled back)".into(),
                };
                if let Some(s) = &mut self.scan {
                    s.dry_run = Some(RunView {
                        version,
                        plan,
                        impact,
                        result,
                    });
                    self.drawer = Drawer::DryRun;
                }
            }
            Job::Execute { plan, impact } => {
                let result = ran(result);
                match &result {
                    Ok(r) if r.committed => {
                        let (deleted, updated) = run_totals(&plan, r);
                        let text =
                            format!("Purge committed: {deleted} row(s) deleted, {updated} updated");
                        app.toasts.success(text.clone());
                        app.status = text;
                    }
                    Ok(_) => {
                        app.toasts
                            .error("The purge failed and was rolled back: nothing was changed");
                        app.status = "Purge failed (rolled back)".into();
                    }
                    Err(e) => {
                        app.toasts.error(format!("Purge failed: {e}"));
                        app.status = "Purge failed".into();
                    }
                }
                if let Some(s) = &mut self.scan {
                    let version = s.version;
                    s.executed = Some(RunView {
                        version,
                        plan,
                        impact,
                        result,
                    });
                    self.drawer = Drawer::Results;
                }
                self.confirm = None;
            }
        }
    }

    fn scanned(
        &mut self,
        id: u64,
        r: ScanResult,
        filter: String,
        limit: usize,
        overrides: Overrides,
        app: &mut AppContext,
    ) {
        let plan = Arc::new(generator::plan(&r.graph, &overrides));
        let all_keys = Arc::new(r.keys);
        app.status = format!(
            "Scanned {}: {} root row(s), {} row(s) to delete in {} table(s) ({})",
            r.graph.root().display(),
            all_keys.len(),
            r.impact.total_deleted(),
            r.impact.tables_affected(&r.graph, &plan),
            fmt_duration(r.impact.elapsed)
        );
        let selection = Selection {
            graph: r.graph.clone(),
            overrides: overrides.clone(),
            keys: all_keys.clone(),
        };
        if plan.has_blockers() || self.drawer == Drawer::Results {
            self.drawer = Drawer::Warnings;
        }
        self.overrides = overrides;
        self.clear_scan();
        self.error = None;
        self.scan = Some(Scanned {
            id,
            graph: r.graph,
            filter,
            limit,
            all_keys,
            truncated: r.truncated,
            excluded: HashSet::new(),
            plan: plan.clone(),
            version: 0,
            calc: Calculated {
                version: 0,
                selection,
                plan,
                impact: r.impact,
            },
            script: None,
            dry_run: None,
            executed: None,
        });
    }

    fn save_export(&self, app: &mut AppContext, format: ExportFormat, stem: &str, page: &RowsPage) {
        let Some(ctx) = &self.ctx else { return };
        let rows = page.output.rows.iter().map(|r| r.as_slice());
        let file = match format {
            ExportFormat::Csv => SaveFile {
                title: "Export rows as CSV",
                file_name: format!("{stem}.csv"),
                filter_name: "CSV",
                extensions: &["csv"],
                contents: export::to_csv(&page.output.columns, rows),
            },
            ExportFormat::Json => SaveFile {
                title: "Export rows as JSON",
                file_name: format!("{stem}.json"),
                filter_name: "JSON",
                extensions: &["json"],
                contents: export::to_json(&page.output.columns, rows),
            },
        };
        app.save_file(ctx, file);
    }

    fn save_backup(&self, app: &mut AppContext, data: BackupData) {
        let Some(ctx) = &self.ctx else { return };
        let stem = self
            .scan
            .as_ref()
            .map(|s| file_stem(&s.graph.root().display()))
            .unwrap_or_else(|| "purge".into());
        match data {
            BackupData::Json(text) => app.save_file(
                ctx,
                SaveFile {
                    title: "Save purge backup (JSON)",
                    file_name: format!("{stem}_purge_backup.json"),
                    filter_name: "JSON",
                    extensions: &["json"],
                    contents: text,
                },
            ),
            BackupData::Sql(text) => app.save_file(
                ctx,
                SaveFile {
                    title: "Save purge restore script",
                    file_name: format!("{stem}_purge_restore.sql"),
                    filter_name: "SQL",
                    extensions: &["sql"],
                    contents: text,
                },
            ),
            BackupData::Csv(files) => {
                app.toasts.info(format!(
                    "Choose a folder for {} CSV file(s); files with the same names are replaced",
                    files.len()
                ));
                app.save_files_to_folder(ctx, "Choose a folder for the CSV backup", files);
            }
        }
    }

    // ---- UI: setup bar ----------------------------------------------------------

    fn setup_bar(&mut self, ui: &mut Ui, app: &mut AppContext) {
        let locked = self.root_locked();
        let problem = self.scan_problem(app);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Root table").strong());
            self.table_picker(ui, app, locked);
            ui.separator();
            ui.label("Row limit");
            ui.add_enabled(
                !locked,
                egui::DragValue::new(&mut self.limit)
                    .range(1..=MAX_ROOT_ROWS)
                    .speed(10),
            )
            .on_hover_text(
                "Scan at most this many root rows (in key order). Purge the rest in later batches.",
            );
            ui.separator();
            ui.add_enabled(
                !locked,
                egui::Checkbox::new(&mut self.allow_unfiltered, "Allow unfiltered"),
            )
            .on_hover_text(
                "Allow an empty WHERE: every row of the root table, up to the row limit",
            );
            ui.separator();
            let scan = ui
                .add_enabled(
                    problem.is_none() && !locked,
                    egui::Button::new(RichText::new("🔎 Scan & Preview").strong()),
                )
                .on_hover_text(
                    "Read the foreign-key graph and count the affected rows in a read-only \
                     transaction that is rolled back (Ctrl+Enter)",
                );
            if scan.clicked() {
                self.start_scan(app);
            }
            let cancellable = self.pending.iter().any(|p| !p.cancelled);
            if ui
                .add_enabled(cancellable, egui::Button::new("■ Cancel"))
                .on_hover_text("Ask the server to cancel this tab's running work")
                .clicked()
            {
                self.cancel_all(app);
            }
        });

        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("WHERE").monospace().strong().color(BLUE))
                .on_hover_text(
                    "Condition selecting the root rows. It only runs inside the read-only \
                     preview; the purge itself uses the reviewed row keys.",
                );
            let dark = ui.visuals().dark_mode;
            let filter_job = &mut self.filter_job;
            let mut layouter = |ui: &Ui, text: &dyn egui::TextBuffer, wrap_width: f32| {
                let key = {
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    text.as_str().hash(&mut h);
                    dark.hash(&mut h);
                    wrap_width.to_bits().hash(&mut h);
                    h.finish()
                };
                if filter_job.as_ref().map(|(k, _)| *k) != Some(key) {
                    let mut job = highlight_sql(text.as_str(), FontId::monospace(13.0), dark);
                    job.wrap.max_width = wrap_width;
                    *filter_job = Some((key, job));
                }
                let job = filter_job
                    .as_ref()
                    .map(|(_, j)| j.clone())
                    .unwrap_or_default();
                ui.ctx().fonts_mut(|f| f.layout_job(job))
            };
            ui.add(
                TextEdit::multiline(&mut self.filter)
                    .code_editor()
                    .desired_rows(2)
                    .desired_width(f32::INFINITY)
                    .hint_text("status = 'archived' AND created_at < now() - interval '2 years'")
                    .layouter(&mut layouter),
            );
        });

        ui.add_space(2.0);
        self.status_line(ui, problem.as_deref());
        if let Some(e) = &self.error {
            ui.add_space(4.0);
            error_frame(ui, "Scan failed", e);
        }
    }

    fn table_picker(&mut self, ui: &mut Ui, app: &AppContext, locked: bool) {
        let text = self.root.as_ref().map_or_else(
            || "Pick here or in the sidebar…".to_owned(),
            |t| format!("{}.{}", t.schema, t.name),
        );
        let mut picked = None;
        ui.add_enabled_ui(!locked, |ui| {
            egui::ComboBox::from_id_salt(("purge-root", self.id))
                .selected_text(text)
                .width(300.0)
                .height(420.0)
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .show_ui(ui, |ui| {
                    ui.label(
                        RichText::new("Tip: clicking a table in the sidebar also sets the root.")
                            .small()
                            .weak(),
                    );
                    ui.add(
                        TextEdit::singleline(&mut self.table_search)
                            .hint_text("🔍 Search tables")
                            .desired_width(280.0),
                    );
                    let needle = self.table_search.trim().to_lowercase();
                    let mut shown = 0;
                    for t in &app.tables {
                        let name = format!("{}.{}", t.schema, t.name);
                        if !needle.is_empty() && !name.to_lowercase().contains(&needle) {
                            continue;
                        }
                        if shown == PICKER_LIMIT {
                            ui.label(RichText::new("… more tables: refine the search").weak());
                            break;
                        }
                        shown += 1;
                        if ui
                            .selectable_label(self.root.as_ref() == Some(t), name)
                            .clicked()
                        {
                            picked = Some(t.clone());
                            ui.close();
                        }
                    }
                    if shown == 0 {
                        ui.label(
                            RichText::new(if app.tables.is_empty() {
                                "No tables loaded (connect first)."
                            } else {
                                "No table matches."
                            })
                            .weak(),
                        );
                    }
                });
        });
        if let Some(t) = picked {
            self.set_root(t);
        }
    }

    fn status_line(&self, ui: &mut Ui, problem: Option<&str>) {
        ui.horizontal_wrapped(|ui| {
            if let Some(p) = self.scanning() {
                ui.spinner();
                ui.label(format!(
                    "{}… {}",
                    p.job.describe(),
                    fmt_duration(p.started.elapsed())
                ));
                if p.cancelled {
                    ui.label(RichText::new("cancel requested").color(AMBER));
                }
                ui.separator();
            }
            if let Some(s) = &self.scan {
                let c = &s.calc;
                ui.label(RichText::new(s.graph.root().display()).strong());
                ui.label(format!(
                    "{} of {} root row(s) selected",
                    s.selected_count(),
                    s.all_keys.len()
                ));
                if s.truncated {
                    chip(ui, "LIMIT REACHED", AMBER).on_hover_text(
                        "More rows match the WHERE condition than the row limit; only the \
                         first rows (by key) were scanned",
                    );
                }
                ui.separator();
                ui.label(format!(
                    "{} table(s) affected",
                    c.impact.tables_affected(&s.graph, &c.plan)
                ));
                ui.label(
                    RichText::new(format!("{} row(s) targeted", c.impact.total_deleted()))
                        .strong()
                        .color(RED),
                );
                if c.impact.total_updated() > 0 {
                    ui.label(
                        RichText::new(format!("{} row(s) updated", c.impact.total_updated()))
                            .color(BLUE),
                    );
                }
                ui.label(
                    RichText::new(format!("counted in {}", fmt_duration(c.impact.elapsed))).weak(),
                );
                if !s.fresh() {
                    chip(ui, "OUT OF DATE", AMBER).on_hover_text(
                        "The row selection or the foreign-key choices changed since these \
                         counts: press Recalculate Impact",
                    );
                }
                if s.filter != self.filter.trim() && s.executed.is_none() {
                    ui.label(
                        RichText::new("WHERE changed since the scan: scan again to apply it")
                            .small()
                            .color(AMBER),
                    );
                }
                if let Some(ex) = &s.executed {
                    let committed = ex.result.as_ref().is_ok_and(|r| r.committed);
                    chip(
                        ui,
                        if committed {
                            "EXECUTED"
                        } else {
                            "EXECUTION FAILED"
                        },
                        if committed { GREEN } else { RED },
                    );
                    ui.label(
                        RichText::new(
                            "This preview is stale: scan again before purging more rows.",
                        )
                        .color(AMBER),
                    );
                }
            } else if let Some(p) = problem
                && self.scanning().is_none()
            {
                ui.label(RichText::new(p).color(AMBER));
            }
        });
        if self.scan.is_some()
            && let Some(p) = problem
            && self.scanning().is_none()
            && !(self.root.is_none() || self.filter.trim().is_empty() && !self.allow_unfiltered)
        {
            ui.label(RichText::new(p).small().color(AMBER));
        }
    }

    // ---- UI: left pane ----------------------------------------------------------

    fn left_ui(&mut self, ui: &mut Ui, app: &mut AppContext) {
        let scanning = self.scanning().is_some();
        let Some(s) = &self.scan else { return };
        let fresh = s.fresh();
        let executed = s.executed.is_some();
        let mut recalc = false;
        let mut reset = false;
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.left_view, LeftView::Tree, "🌳 Dependency tree");
            ui.selectable_value(&mut self.left_view, LeftView::Order, "🔢 Deletion order");
        });
        ui.horizontal_wrapped(|ui| {
            if self.left_view == LeftView::Tree {
                ui.checkbox(&mut self.hide_empty, "Hide 0-row tables")
                    .on_hover_text("Hide tables (and their subtrees) where no row is affected");
            }
            if !self.overrides.is_empty()
                && !executed
                && ui
                    .small_button("Reset choices")
                    .on_hover_text("Go back to each foreign key's own ON DELETE rule")
                    .clicked()
            {
                reset = true;
            }
            if !fresh && !executed {
                let button = egui::Button::new(
                    RichText::new("⟳ Recalculate Impact")
                        .strong()
                        .color(Color32::WHITE),
                )
                .fill(Color32::from_rgb(0xc0, 0x80, 0x10));
                if ui
                    .add_enabled(!scanning && app.connected().is_some(), button)
                    .on_hover_text("Count the affected rows again for the current choices")
                    .clicked()
                {
                    recalc = true;
                }
            }
        });
        ui.separator();
        let mut out = TreeOut::default();
        let selected = self.node;
        ScrollArea::both()
            .id_salt(("purge-left", self.id))
            .auto_shrink([false; 2])
            .show(ui, |ui| match self.left_view {
                LeftView::Tree => {
                    let cx = TreeCtx {
                        graph: &s.graph,
                        plan: &s.plan,
                        calc: &s.calc,
                        fresh,
                        hide_empty: self.hide_empty,
                        selected,
                        editable: !executed && !scanning,
                    };
                    let mut path = Vec::new();
                    let mut seen = HashSet::new();
                    tree_node(ui, &cx, FkGraph::ROOT, None, &mut path, &mut seen, &mut out);
                }
                LeftView::Order => {
                    out.select =
                        order_list(ui, self.id, &s.graph, &s.plan, &s.calc, fresh, selected);
                }
            });
        if let Some(n) = out.select {
            self.select_node(n);
        }
        if let Some((e, choice)) = out.set {
            self.set_override(e, choice);
        }
        if reset {
            self.overrides.clear();
            self.replan();
        }
        if recalc {
            self.recalculate(app);
        }
    }

    // ---- UI: data inspector -----------------------------------------------------

    fn central_ui(&mut self, ui: &mut Ui, app: &mut AppContext) {
        let Some(desired) = self.desired_rows() else {
            intro(ui);
            return;
        };
        let Some(s) = &self.scan else { return };
        let graph = s.graph.clone();
        let node_name = graph.nodes[self.node].display();
        let total = if desired.root_select {
            s.all_keys.len() as u64
        } else {
            s.calc.deleted(self.node) + s.calc.updated_rows(&graph, self.node)
        };
        let (selected_count, all) = (s.selected_count(), s.all_keys.len());
        let fresh = s.fresh();
        let editable = s.executed.is_none() && self.scanning().is_none();
        let exporting = self.has_pending(|j| matches!(j, Job::Export { .. }));
        let connected = app.connected().is_some();

        let (root_select, page_size) = (self.root_select, self.page_size);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(&node_name).heading().strong());
            if self.node == FkGraph::ROOT {
                ui.selectable_value(&mut self.root_select, true, "☑ Choose root rows")
                    .on_hover_text(
                        "The rows matched by the WHERE condition: untick rows to keep them",
                    );
                ui.selectable_value(&mut self.root_select, false, "Affected rows")
                    .on_hover_text(
                        "Rows of this table that would be deleted: the selected rows plus \
                         rows reached through self-references or cycles",
                    );
            }
        });
        if self.root_select != root_select {
            self.offset = 0;
        }

        let mut select_all = None;
        let mut export = None;
        ui.horizontal_wrapped(|ui| {
            if desired.root_select {
                ui.label(RichText::new(format!("{selected_count} of {all} selected")).strong());
                if ui
                    .add_enabled(
                        editable && selected_count < all,
                        egui::Button::new("Select All"),
                    )
                    .clicked()
                {
                    select_all = Some(true);
                }
                if ui
                    .add_enabled(
                        editable && selected_count > 0,
                        egui::Button::new("Deselect All"),
                    )
                    .clicked()
                {
                    select_all = Some(false);
                }
                ui.separator();
            } else if !fresh {
                ui.label(
                    RichText::new("Rows of the last calculation (press Recalculate Impact)")
                        .small()
                        .color(AMBER),
                );
            }
            egui::ComboBox::from_id_salt(("purge-page", self.id))
                .selected_text(format!("{} / page", self.page_size))
                .width(100.0)
                .show_ui(ui, |ui| {
                    for n in PAGE_SIZES {
                        ui.selectable_value(&mut self.page_size, n, format!("{n} / page"));
                    }
                });
            if ui
                .add_enabled(self.offset > 0, egui::Button::new("◀"))
                .on_hover_text("Previous page")
                .clicked()
            {
                self.offset = self.offset.saturating_sub(self.page_size);
            }
            let last = (self.offset as u64 + self.page_size as u64).min(total);
            if total == 0 {
                ui.label("No rows");
            } else {
                ui.label(format!("Rows {}–{last} of {total}", self.offset + 1));
            }
            if ui
                .add_enabled(last < total, egui::Button::new("▶"))
                .on_hover_text("Next page")
                .clicked()
            {
                self.offset += self.page_size;
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let ok = total > 0 && connected && !exporting;
                let hint = if desired.root_select {
                    "the selected root rows"
                } else {
                    "every affected row of this table (all pages)"
                };
                if ui
                    .add_enabled(ok, egui::Button::new("Export JSON…"))
                    .on_hover_text(format!("Save {hint} as JSON"))
                    .clicked()
                {
                    export = Some(ExportFormat::Json);
                }
                if ui
                    .add_enabled(ok, egui::Button::new("Export CSV…"))
                    .on_hover_text(format!("Save {hint} as CSV"))
                    .clicked()
                {
                    export = Some(ExportFormat::Csv);
                }
                if exporting {
                    ui.spinner();
                }
            });
        });
        if self.page_size != page_size {
            self.offset = 0;
        }
        if let Some(on) = select_all {
            self.set_all_checked(on);
        }
        if let Some(f) = export {
            self.export_rows(app, f);
        }
        ui.add_space(2.0);

        let Some(desired) = self.desired_rows() else {
            return;
        };
        if let Some((k, e)) = &self.rows_error
            && *k == desired
        {
            error_frame(ui, "Loading rows failed", e);
            if ui.button("Retry").clicked() {
                self.rows_error = None;
            }
            return;
        }
        match &mut self.rows {
            Some(r) if r.key == desired => {
                if r.table.output.rows.is_empty() {
                    ui.label(RichText::new("No rows on this page.").weak());
                } else {
                    r.table.filter_bar(ui);
                    r.table.table(ui, self.id, app);
                }
            }
            _ if total == 0 && !desired.root_select => {
                ui.add_space(20.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new(format!("No rows of {node_name} are affected."))
                            .size(15.0)
                            .weak(),
                    );
                });
            }
            _ => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Loading rows (read only)…");
                });
            }
        }
    }

    // ---- UI: bottom drawer ------------------------------------------------------

    fn drawer_ui(&mut self, ui: &mut Ui, app: &mut AppContext) {
        if self.drawer == Drawer::Sql {
            self.ensure_script(app);
        }
        let dry_block = self.run_blocker(app, false);
        let exec_block = self.run_blocker(app, true);
        let backup_busy = self.has_pending(|j| matches!(j, Job::Backup));
        let connected = app.connected().is_some();
        let Some(s) = &self.scan else { return };
        let warnings = all_warnings(s, self.large_threshold);
        let blockers = warnings
            .iter()
            .filter(|w| w.severity == Severity::Blocker)
            .count();
        let warns = warnings
            .iter()
            .filter(|w| w.severity == Severity::Warning)
            .count();
        let backup_ok = s.fresh() && !backup_busy && connected && s.selected_count() > 0;
        let executed = s.executed.is_some();
        let mut action = None;

        ui.horizontal(|ui| {
            let label = if blockers > 0 {
                RichText::new(format!(
                    "⛔ Safety ({blockers} blocker(s), {warns} warning(s))"
                ))
                .color(RED)
            } else if warns > 0 {
                RichText::new(format!("⚠ Safety ({warns} warning(s))")).color(AMBER)
            } else {
                RichText::new("✔ Safety")
            };
            ui.selectable_value(&mut self.drawer, Drawer::Warnings, label);
            ui.selectable_value(&mut self.drawer, Drawer::Sql, "📜 SQL script");
            ui.selectable_value(&mut self.drawer, Drawer::DryRun, "▶ Dry run");
            if executed {
                ui.selectable_value(
                    &mut self.drawer,
                    Drawer::Results,
                    RichText::new("🗑 Purge result").strong(),
                );
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let exec = ui.add_enabled(
                    exec_block.is_none(),
                    egui::Button::new(
                        RichText::new("🗑 Execute Purge…")
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(DANGER),
                );
                let exec = match &exec_block {
                    Some(why) => exec.on_disabled_hover_text(why.as_str()),
                    None => exec.on_hover_text("Delete the rows for real, after a confirmation"),
                };
                if exec.clicked() {
                    action = Some(DrawerAction::Confirm);
                }
                let dry = ui.add_enabled(dry_block.is_none(), egui::Button::new("▶ Dry Run"));
                let dry = match &dry_block {
                    Some(why) => dry.on_disabled_hover_text(why.as_str()),
                    None => dry.on_hover_text(
                        "Run the script in a transaction that is always rolled back and \
                         compare the row counts with the preview",
                    ),
                };
                if dry.clicked() {
                    action = Some(DrawerAction::DryRun);
                }
                ui.add_enabled_ui(backup_ok, |ui| {
                    ui.menu_button("💾 Backup", |ui| {
                        if ui
                            .button("Full backup as JSON…")
                            .on_hover_text("Every affected row of every table in one JSON document")
                            .clicked()
                        {
                            action = Some(DrawerAction::Backup(BackupFormat::Json));
                            ui.close();
                        }
                        if ui
                            .button("Full backup as CSV files…")
                            .on_hover_text("One CSV file per table, written to a folder you choose")
                            .clicked()
                        {
                            action = Some(DrawerAction::Backup(BackupFormat::Csv));
                            ui.close();
                        }
                        ui.separator();
                        if ui
                            .button("Restore script (INSERT SQL)…")
                            .on_hover_text(
                                "A .sql script that undoes the purge: INSERTs every deleted row, \
                                 parents before children (the reverse of the delete order), then \
                                 UPDATEs detached rows back to their foreign-key values. One \
                                 transaction.",
                            )
                            .clicked()
                        {
                            action = Some(DrawerAction::Backup(BackupFormat::Sql));
                            ui.close();
                        }
                    })
                    .response
                    .on_disabled_hover_text("Recalculate the impact first");
                });
                if backup_busy {
                    ui.spinner();
                }
                if ui
                    .button("💾 Save .sql…")
                    .on_hover_text("Save the purge script")
                    .clicked()
                {
                    action = Some(DrawerAction::SaveSql);
                }
                if ui
                    .button("📋 Copy SQL")
                    .on_hover_text("Copy the purge script to the clipboard")
                    .clicked()
                {
                    action = Some(DrawerAction::CopySql);
                }
            });
        });
        ui.separator();

        match self.drawer {
            Drawer::Warnings => self.warnings_view(ui, &warnings),
            Drawer::Sql => self.sql_view(ui),
            Drawer::DryRun => self.dry_run_view(ui),
            Drawer::Results => self.results_view(ui),
        }

        match action {
            Some(DrawerAction::CopySql) => {
                self.ensure_script(app);
                if let Some(text) = self.script_text() {
                    app.copy_text(ui.ctx(), text);
                    app.toasts.success("Purge script copied");
                }
            }
            Some(DrawerAction::SaveSql) => {
                self.ensure_script(app);
                if let (Some(text), Some(s)) = (self.script_text(), &self.scan) {
                    app.save_file(
                        ui.ctx(),
                        SaveFile {
                            title: "Save purge script",
                            file_name: format!(
                                "purge_{}.sql",
                                file_stem(&s.graph.root().display())
                            ),
                            filter_name: "SQL",
                            extensions: &["sql"],
                            contents: text,
                        },
                    );
                }
            }
            Some(DrawerAction::Backup(f)) => self.backup(app, f),
            Some(DrawerAction::DryRun) => self.dry_run(app),
            Some(DrawerAction::Confirm) => self.confirm = Some(Confirm::default()),
            None => {}
        }
    }

    fn script_text(&self) -> Option<String> {
        self.scan
            .as_ref()
            .and_then(|s| s.script.as_ref())
            .map(|c| c.text.clone())
    }

    fn warnings_view(&mut self, ui: &mut Ui, warnings: &[SafetyWarning]) {
        ui.horizontal(|ui| {
            ui.label("Warn about large deletions above");
            ui.add(
                egui::DragValue::new(&mut self.large_threshold)
                    .range(1..=100_000_000)
                    .speed(10),
            );
            ui.label("rows");
        });
        ui.add_space(4.0);
        ScrollArea::vertical()
            .id_salt(("purge-warnings", self.id))
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                for w in warnings {
                    warning_row(ui, w);
                    ui.add_space(4.0);
                }
                if warnings.is_empty() {
                    ui.label(RichText::new("No warnings.").weak());
                }
            });
    }

    fn sql_view(&mut self, ui: &mut Ui) {
        let id = self.id;
        let Some(s) = &mut self.scan else { return };
        let fresh = s.fresh();
        let Some(c) = &mut s.script else { return };
        if !fresh {
            ui.label(
                RichText::new(
                    "The script follows the current choices, but its header has no counts: \
                     press Recalculate Impact.",
                )
                .small()
                .color(AMBER),
            );
        }
        let dark = ui.visuals().dark_mode;
        let shown: &str = if c.text.len() > MAX_SCRIPT_SHOWN {
            let mut end = MAX_SCRIPT_SHOWN;
            while !c.text.is_char_boundary(end) {
                end -= 1;
            }
            ui.label(
                RichText::new(format!(
                    "Showing the first {} KB of {} KB: use Copy SQL or Save .sql for the whole script.",
                    MAX_SCRIPT_SHOWN / 1024,
                    c.text.len() / 1024
                ))
                .small()
                .color(AMBER),
            );
            &c.text[..end]
        } else {
            &c.text
        };
        if c.highlighted.as_ref().map(|(d, _)| *d) != Some(dark) {
            c.highlighted = Some((dark, highlight_sql(shown, FontId::monospace(12.5), dark)));
        }
        let job = c
            .highlighted
            .as_ref()
            .map(|(_, j)| j.clone())
            .unwrap_or_default();
        let mut layouter = |ui: &Ui, _text: &dyn egui::TextBuffer, _wrap: f32| {
            let mut job = job.clone();
            job.wrap.max_width = f32::INFINITY;
            ui.ctx().fonts_mut(|f| f.layout_job(job))
        };
        Frame::new()
            .fill(ui.visuals().extreme_bg_color)
            .corner_radius(CornerRadius::same(4))
            .inner_margin(Margin::same(4))
            .show(ui, |ui| {
                ScrollArea::both()
                    .id_salt(("purge-sql", id))
                    .auto_shrink([false; 2])
                    .show(ui, |ui| {
                        let mut text: &str = shown;
                        ui.add(
                            TextEdit::multiline(&mut text)
                                .code_editor()
                                .frame(Frame::NONE)
                                .desired_width(f32::INFINITY)
                                .layouter(&mut layouter),
                        );
                    });
            });
    }

    fn dry_run_view(&self, ui: &mut Ui) {
        let Some(s) = &self.scan else { return };
        if self.has_pending(|j| matches!(j, Job::DryRun { .. })) {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Dry run in progress (the transaction will be rolled back)…");
            });
        }
        match &s.dry_run {
            None => {
                ui.label(
                    RichText::new(
                        "A dry run executes the exact purge script inside a transaction that is \
                         always rolled back, checks deferred constraints, and compares each \
                         statement's row count with the preview. No data is changed.",
                    )
                    .weak(),
                );
            }
            Some(v) => {
                if v.version != s.version {
                    ui.label(
                        RichText::new(
                            "The selection or choices changed since this dry run: run it again.",
                        )
                        .color(AMBER),
                    );
                }
                outcome_view(ui, Id::unique(("purge-dry", self.id)), &s.graph, v, false);
            }
        }
    }

    fn results_view(&self, ui: &mut Ui) {
        let Some(s) = &self.scan else { return };
        if self.has_pending(|j| matches!(j, Job::Execute { .. })) {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Executing the purge…");
            });
        }
        if let Some(v) = &s.executed {
            outcome_view(ui, Id::unique(("purge-exec", self.id)), &s.graph, v, true);
        }
    }

    fn confirm_dialog(&mut self, ctx: &egui::Context, app: &mut AppContext) {
        let blocked = self.run_blocker(app, true);
        let (Some(confirm), Some(s)) = (&mut self.confirm, &self.scan) else {
            self.confirm = None;
            return;
        };
        let root = s.graph.root();
        let c = &s.calc;
        let graph = &s.graph;
        let mut execute = false;
        let mut cancel = false;
        let db = app
            .server
            .as_ref()
            .map(|i| {
                format!(
                    "database \"{}\" at {} as \"{}\"",
                    i.database, app.endpoint, i.user
                )
            })
            .unwrap_or_default();

        let response = egui::Modal::new(Id::unique(("purge-confirm", self.id))).show(ctx, |ui| {
            ui.set_width(580.0);
            ui.heading(RichText::new("⚠ Permanently delete rows?").color(RED));
            ui.add_space(6.0);
            ui.label(format!(
                "This deletes {} row(s) and updates {} row(s) in {} table(s) of {db}, starting \
                 from {} selected row(s) of {}. Everything runs in one transaction and DELETE \
                 triggers fire. There is no undo.",
                c.impact.total_deleted(),
                c.impact.total_updated(),
                c.impact.tables_affected(graph, &c.plan),
                s.selected_count(),
                root.display()
            ));
            ui.add_space(4.0);
            ScrollArea::vertical()
                .max_height(180.0)
                .id_salt("purge-confirm-tables")
                .show(ui, |ui| {
                    egui::Grid::new("purge-confirm-grid")
                        .striped(true)
                        .num_columns(3)
                        .show(ui, |ui| {
                            for (n, node) in graph.nodes.iter().enumerate() {
                                let (d, u) = (c.deleted(n), c.updated_rows(graph, n));
                                if d == 0 && u == 0 {
                                    continue;
                                }
                                ui.label(node.display());
                                ui.label(if d > 0 {
                                    RichText::new(format!("{d} deleted")).monospace().color(RED)
                                } else {
                                    RichText::new("")
                                });
                                ui.label(if u > 0 {
                                    RichText::new(format!("{u} updated"))
                                        .monospace()
                                        .color(BLUE)
                                } else {
                                    RichText::new("")
                                });
                                ui.end_row();
                            }
                        });
                });
            ui.add_space(6.0);
            ui.label(
                RichText::new(
                    "Make sure important data is backed up (💾 Backup) and that the dry run \
                     succeeded.",
                )
                .strong()
                .color(RED),
            );
            if let Some(why) = &blocked {
                ui.label(RichText::new(format!("Cannot execute: {why}")).color(RED));
            }
            ui.add_space(4.0);
            ui.checkbox(
                &mut confirm.acknowledged,
                "I have reviewed the affected rows and backed up important data.",
            );
            ui.label(format!(
                "Type the root table name ({}) to confirm:",
                root.name
            ));
            ui.add(TextEdit::singleline(&mut confirm.typed).desired_width(f32::INFINITY));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
                let ok =
                    blocked.is_none() && confirm.acknowledged && confirm.typed.trim() == root.name;
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add_enabled(
                            ok,
                            egui::Button::new(
                                RichText::new("Permanently Delete Rows")
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(DANGER),
                        )
                        .clicked()
                    {
                        execute = true;
                    }
                });
            });
        });
        if response.should_close() {
            cancel = true;
        }
        if execute {
            self.confirm = None;
            self.execute(app);
        } else if cancel {
            self.confirm = None;
        }
    }

    /// Debug-build UI automation (see `ui::devtools`).
    #[cfg(debug_assertions)]
    pub fn dev_action(&mut self, action: &str, app: &mut AppContext) {
        match action.split_once('=') {
            Some(("where", w)) => self.filter = w.to_owned(),
            Some(("limit", n)) => self.limit = n.parse().unwrap_or(self.limit),
            Some(("node", n)) => {
                if let Ok(n) = n.parse() {
                    self.select_node(n);
                }
            }
            Some(("detach", e)) => {
                if let Ok(e) = e.parse() {
                    self.set_override(e, EdgeOverride::SetNull);
                }
            }
            Some(("uncheck", n)) => {
                if let (Ok(n), Some(s)) = (n.parse::<usize>(), &mut self.scan) {
                    s.excluded.extend(s.all_keys.iter().take(n).cloned());
                    s.version += 1;
                    self.refresh_checks();
                }
            }
            _ => match action {
                "scan" => self.start_scan(app),
                "unfiltered" => self.allow_unfiltered = true,
                "recalc" => self.recalculate(app),
                "tree" => self.left_view = LeftView::Tree,
                "order" => self.left_view = LeftView::Order,
                "hide0" => self.hide_empty = true,
                "affected" => self.root_select = false,
                "warnings" => self.drawer = Drawer::Warnings,
                "sql" => self.drawer = Drawer::Sql,
                "dryrun" => self.dry_run(app),
                // Skips the confirmation dialog: scratch databases only.
                "execute" => self.execute(app),
                "confirm" => {
                    self.confirm = Some(Confirm {
                        acknowledged: true,
                        typed: String::new(),
                    })
                }
                "inspect" => {
                    if let Some(r) = &mut self.rows {
                        r.table.inspected = r.table.first_visible();
                    }
                }
                _ => {}
            },
        }
    }
}

fn ran(result: Result<PurgeResponse, String>) -> Result<DryRunResult, String> {
    match result? {
        PurgeResponse::Ran(r) => Ok(r),
        _ => Err("unexpected response".into()),
    }
}

/// Rows deleted and updated by a run's step statements.
fn run_totals(plan: &PurgePlan, r: &DryRunResult) -> (u64, u64) {
    let mut deleted = 0;
    let mut updated = 0;
    for o in &r.statements {
        match o.step.and_then(|i| plan.steps.get(i)) {
            Some(PurgeStep::Delete { .. }) => deleted += o.rows,
            Some(PurgeStep::Update { .. }) => updated += o.rows,
            _ => {}
        }
    }
    (deleted, updated)
}

/// Structural and impact warnings, blockers first.
fn all_warnings(s: &Scanned, threshold: u64) -> Vec<SafetyWarning> {
    let mut w = s.plan.warnings.clone();
    w.extend(generator::impact_warnings(
        &s.graph,
        &s.calc.impact,
        threshold,
        s.truncated,
        s.limit,
    ));
    w.sort_by_key(|w| std::cmp::Reverse(w.severity));
    w
}

fn severity_color(severity: Severity) -> Color32 {
    match severity {
        Severity::Info => BLUE,
        Severity::Warning => AMBER,
        Severity::Blocker => RED,
    }
}

fn warning_row(ui: &mut Ui, w: &SafetyWarning) {
    let color = severity_color(w.severity);
    Frame::new()
        .stroke(Stroke::new(1.0, color.gamma_multiply(0.5)))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                chip(ui, w.severity.label(), color);
                ui.label(RichText::new(&w.title).strong());
            });
            ui.add(egui::Label::new(RichText::new(&w.detail).small()).wrap());
        });
}

/// Step-by-step comparison of a dry run or execution with the preview.
fn outcome_view(ui: &mut Ui, id: Id, graph: &FkGraph, v: &RunView, real: bool) {
    let r = match &v.result {
        Err(e) => {
            error_frame(
                ui,
                if real {
                    "Purge failed"
                } else {
                    "Dry run failed"
                },
                e,
            );
            return;
        }
        Ok(r) => r,
    };
    let (text, color) = match (real, r.committed, r.error.is_some()) {
        (true, true, _) => (
            format!(
                "✔ Committed in {}: the rows below were permanently changed.",
                fmt_duration(r.elapsed)
            ),
            GREEN,
        ),
        (true, false, _) => (
            "⛔ The purge failed and was rolled back: nothing was changed.".to_owned(),
            RED,
        ),
        (false, _, false) => (
            format!(
                "✔ Dry run succeeded in {} and was rolled back: no data was changed.",
                fmt_duration(r.elapsed)
            ),
            GREEN,
        ),
        (false, _, true) => (
            "⛔ The dry run failed (rolled back): the real purge would fail the same way."
                .to_owned(),
            RED,
        ),
    };
    ui.label(RichText::new(text).strong().color(color));
    if let Some(e) = &r.error {
        error_frame(ui, "PostgreSQL error", e);
    }
    ui.add_space(4.0);
    ScrollArea::vertical()
        .id_salt(id.with("scroll"))
        .auto_shrink([false; 2])
        .show(ui, |ui| {
            egui::Grid::new(id.with("grid"))
                .striped(true)
                .num_columns(5)
                .spacing([16.0, 4.0])
                .show(ui, |ui| {
                    for h in [
                        "#",
                        "Table",
                        "Previewed",
                        if real { "Affected" } else { "Dry Run" },
                        "Status",
                    ] {
                        ui.label(RichText::new(h).strong());
                    }
                    ui.end_row();
                    let count = |n: Option<u64>| {
                        RichText::new(n.map_or_else(|| "—".to_owned(), |n| n.to_string()))
                            .monospace()
                    };
                    for i in 0..v.plan.steps.len() {
                        ui.label(RichText::new(format!("{}.", i + 1)).monospace().weak());
                        ui.label(generator::step_label(graph, &v.plan, i));
                        let previewed = v.impact.step_rows(&v.plan, i);
                        let actual = r.step_rows(i);
                        ui.label(count(previewed));
                        ui.label(count(actual));
                        let (status, color) = match (actual, previewed) {
                            (None, _) if r.error.is_some() => ("not run".to_owned(), GREY),
                            (None, _) => ("—".to_owned(), GREY),
                            (Some(_), _) if real && !r.committed => {
                                ("rolled back".to_owned(), AMBER)
                            }
                            (Some(_), None) => ("✔ ran".to_owned(), GREEN),
                            (Some(a), Some(p)) if a == p => ("✔ matches".to_owned(), GREEN),
                            (Some(a), Some(p)) => {
                                (format!("⚠ differs by {:+}", a as i64 - p as i64), AMBER)
                            }
                        };
                        ui.label(RichText::new(status).color(color));
                        ui.end_row();
                    }
                });
        });
}

fn intro(ui: &mut Ui) {
    ui.add_space(24.0);
    ui.vertical_centered(|ui| {
        ui.label(RichText::new("🗑 Cascade Delete / Purge").size(20.0).strong());
        ui.add_space(8.0);
        for line in [
            "1. Click the root table in the Tables sidebar (or use the picker), add a WHERE condition, then Scan & Preview (read only).",
            "2. Review the dependency tree and the rows of every affected table; untick rows to keep them.",
            "3. For nullable foreign keys, choose between deleting the referencing rows and detaching them.",
            "4. Check the safety panel, back up, dry run, then execute in one transaction.",
        ] {
            ui.label(RichText::new(line).weak());
        }
        ui.add_space(8.0);
        ui.label(
            RichText::new(
                "Only declared foreign keys are followed. Nothing is changed until you confirm \
                 Execute Purge.",
            )
            .small()
            .weak(),
        );
    });
}

/// `database on host:port as user` for script headers.
fn database_label(app: &AppContext) -> String {
    app.server
        .as_ref()
        .map(|i| format!("{} on {} as {}", i.database, app.endpoint, i.user))
        .unwrap_or_default()
}

/// A file-name-safe version of a name.
fn file_stem(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let s = s.trim_matches(['_', '.']);
    if s.is_empty() {
        "purge".into()
    } else {
        s.into()
    }
}

// ---- dependency tree ---------------------------------------------------------------

#[derive(Default)]
struct TreeOut {
    select: Option<usize>,
    set: Option<(usize, EdgeOverride)>,
}

struct TreeCtx<'a> {
    graph: &'a FkGraph,
    plan: &'a PurgePlan,
    calc: &'a Calculated,
    fresh: bool,
    hide_empty: bool,
    selected: usize,
    editable: bool,
}

impl TreeCtx<'_> {
    fn detached(&self, edge: usize) -> u64 {
        self.calc.impact.detached(&self.calc.plan, edge)
    }

    /// Whether the line for `node`, reached through `via`, is shown.
    fn visible(&self, node: usize, via: Option<usize>) -> bool {
        let Some(e) = via else { return true };
        if !self.hide_empty || !self.fresh {
            return true;
        }
        match self.plan.actions[e] {
            DeleteAction::Delete => self.calc.deleted(node) > 0,
            _ => self.detached(e) > 0,
        }
    }
}

/// One table in the tree: its line and, the first time a deleted table is
/// met, its referencing tables below it.
fn tree_node(
    ui: &mut Ui,
    cx: &TreeCtx<'_>,
    node: usize,
    via: Option<usize>,
    path: &mut Vec<usize>,
    seen: &mut HashSet<usize>,
    out: &mut TreeOut,
) {
    let graph = cx.graph;
    let deletes = via.is_none_or(|e| cx.plan.actions[e] == DeleteAction::Delete);
    let back_edge = path.contains(&node);
    let repeated = !back_edge && seen.contains(&node);
    let expand = deletes && cx.plan.deleted[node] && !back_edge && !repeated;
    if expand {
        seen.insert(node);
    }
    let children: Vec<usize> = if expand {
        graph.child_edges(node).map(|(i, _)| i).collect()
    } else {
        Vec::new()
    };
    if children.is_empty() {
        ui.horizontal(|ui| {
            let indent = ui.spacing().icon_width + ui.spacing().item_spacing.x;
            ui.add_space(indent);
            node_line(ui, cx, node, via, back_edge, repeated, out);
        });
        return;
    }
    let id = ui.make_persistent_id(("purge-node", node, via));
    CollapsingState::load_with_default_open(ui.ctx(), id, path.len() < 4)
        .show_header(ui, |ui| node_line(ui, cx, node, via, false, false, out))
        .body(|ui| {
            path.push(node);
            for e in children {
                let child = graph.edges[e].child;
                if cx.visible(child, Some(e)) {
                    tree_node(ui, cx, child, Some(e), path, seen, out);
                }
            }
            path.pop();
        });
}

fn count_chip(ui: &mut Ui, n: u64, what: &str, color: Color32, stale: bool) {
    let color = if n == 0 { GREY } else { color };
    let text = if stale {
        format!("{n}*")
    } else {
        n.to_string()
    };
    let hint = if stale {
        format!("{n} row(s) {what} at the last calculation; press Recalculate Impact")
    } else {
        format!("{n} row(s) {what}")
    };
    chip(ui, &text, color).on_hover_text(hint);
}

fn node_line(
    ui: &mut Ui,
    cx: &TreeCtx<'_>,
    node: usize,
    via: Option<usize>,
    back_edge: bool,
    repeated: bool,
    out: &mut TreeOut,
) {
    let graph = cx.graph;
    let n = &graph.nodes[node];
    let action = via.map_or(DeleteAction::Delete, |e| cx.plan.actions[e]);
    let deleted = cx.plan.deleted[node];
    let label = if back_edge {
        format!("↻ {}", n.display())
    } else if repeated {
        format!("↗ {}", n.display())
    } else {
        n.display()
    };
    let mut name = RichText::new(label);
    if action == DeleteAction::Delete && !deleted {
        name = name.weak();
    }
    if action != DeleteAction::Delete {
        name = name.italics();
    }
    if ui
        .selectable_label(cx.selected == node, name)
        .on_hover_text(node_tooltip(cx, node, via, back_edge, repeated))
        .clicked()
    {
        out.select = Some(node);
    }

    let stale = !cx.fresh;
    match action {
        DeleteAction::Delete => count_chip(ui, cx.calc.deleted(node), "to delete", RED, stale),
        DeleteAction::SetNull => count_chip(
            ui,
            via.map_or(0, |e| cx.detached(e)),
            "to detach (SET NULL)",
            BLUE,
            stale,
        ),
        DeleteAction::SetDefault => count_chip(
            ui,
            via.map_or(0, |e| cx.detached(e)),
            "to set to their DEFAULT",
            BLUE,
            stale,
        ),
    }

    if via.is_none() {
        chip(ui, "ROOT", PURPLE).on_hover_text("The table you are deleting from");
    }
    if let Some(e) = via.map(|e| &graph.edges[e]) {
        if let Some(b) = e.on_delete.badge() {
            let (color, hint) = match e.on_delete {
                FkAction::Restrict => (
                    RED,
                    "ON DELETE RESTRICT: the referencing rows must be deleted (or detached) first",
                ),
                FkAction::Cascade => (
                    AMBER,
                    "ON DELETE CASCADE: the database would delete these rows anyway; the purge \
                     deletes them explicitly so they are counted",
                ),
                _ => (
                    BLUE,
                    "The database would update these rows; the purge does it explicitly",
                ),
            };
            chip(ui, b, color).on_hover_text(hint);
        }
        if e.is_self_reference() {
            chip(ui, "SELF-REF", AMBER).on_hover_text(
                "The table references itself: the whole subtree is found with WITH RECURSIVE \
                 and deleted in one statement",
            );
        }
        if !e.indexed {
            chip(ui, "UNINDEXED FK", AMBER).on_hover_text(
                "No index starts with the foreign-key columns: finding the referencing rows \
                 scans the whole table",
            );
        }
    }
    if cx.plan.in_cycle[node] {
        chip(ui, "CYCLE", RED).on_hover_text(
            "Part of a foreign-key cycle between tables: see the Safety panel for how it is \
             broken",
        );
    }
    if cx.plan.shared[node] && via.is_some() {
        chip(ui, "SHARED", PURPLE).on_hover_text(
            "Reached through more than one foreign key: rows are collected from every path \
             and deleted once",
        );
    }
    let triggers: &[String] = match action {
        DeleteAction::Delete if deleted => &n.delete_triggers,
        DeleteAction::SetNull | DeleteAction::SetDefault => &n.update_triggers,
        _ => &[],
    };
    if !triggers.is_empty() {
        chip(ui, "TRIGGERS", AMBER).on_hover_text(format!(
            "Triggers fire for every affected row:\n{}",
            triggers.join("\n")
        ));
    }
    if deleted && action == DeleteAction::Delete && n.key.is_ctid() {
        chip(ui, "NO KEY", AMBER)
            .on_hover_text("No primary key or usable unique index: rows are identified by ctid");
    }

    if let Some(ei) = via {
        let e = &graph.edges[ei];
        if e.nullable && cx.editable && cx.plan.affected_edge(graph, ei) {
            let current = cx.plan.actions[ei];
            egui::ComboBox::from_id_salt(("purge-override", ei))
                .selected_text(action_text(current))
                .width(200.0)
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(current == DeleteAction::Delete, "Delete rows")
                        .clicked()
                    {
                        out.set = Some((ei, EdgeOverride::Delete));
                    }
                    if ui
                        .selectable_label(
                            current == DeleteAction::SetNull,
                            "Set FK to NULL (Detach)",
                        )
                        .clicked()
                    {
                        out.set = Some((ei, EdgeOverride::SetNull));
                    }
                })
                .response
                .on_hover_text(
                    "What happens to the rows referencing a deleted row through this foreign key",
                );
        } else if action != DeleteAction::Delete {
            ui.label(RichText::new(action_text(action)).small().weak());
        }
    }
}

fn action_text(action: DeleteAction) -> &'static str {
    match action {
        DeleteAction::Delete => "Delete rows",
        DeleteAction::SetNull => "Set FK to NULL (Detach)",
        DeleteAction::SetDefault => "Set to DEFAULT (database rule)",
    }
}

fn node_tooltip(
    cx: &TreeCtx<'_>,
    node: usize,
    via: Option<usize>,
    back_edge: bool,
    repeated: bool,
) -> String {
    let graph = cx.graph;
    let n = &graph.nodes[node];
    let mut t = format!(
        "{}\nRows identified by {}\n≈{} rows in the table",
        n.display(),
        n.key.describe(),
        n.row_estimate.max(0)
    );
    if let Some(ei) = via {
        let e = &graph.edges[ei];
        let deferrable = match (e.deferrable, e.initially_deferred) {
            (true, true) => ", deferrable (initially deferred)",
            (true, false) => ", deferrable",
            _ => "",
        };
        t.push_str(&format!(
            "\n\nConstraint {}\n{}\nON DELETE {}\n{}{deferrable}, {}",
            e.name,
            e.mapping(graph),
            e.on_delete.sql(),
            if e.nullable {
                "nullable"
            } else {
                "NOT NULL (cannot be detached)"
            },
            if e.indexed { "indexed" } else { "not indexed" },
        ));
    }
    if back_edge {
        t.push_str(
            "\n\nLeads back to a table above (self-reference or cycle); not expanded again.",
        );
    }
    if repeated {
        t.push_str(
            "\n\nAlso reached through another foreign key; its dependencies are shown at its \
             first occurrence.",
        );
    }
    t.push_str("\n\nClick to inspect its rows.");
    t
}

/// The numbered execution order; returns a clicked table.
fn order_list(
    ui: &mut Ui,
    tab: TabId,
    graph: &FkGraph,
    plan: &PurgePlan,
    calc: &Calculated,
    fresh: bool,
    selected: usize,
) -> Option<usize> {
    ui.label(
        RichText::new(
            "Statements run in this order inside one transaction. SET CONSTRAINTS and UPDATE \
             steps (detaches, SET NULL, cycle breaks) come first, then the deletes, leaf to root.",
        )
        .small()
        .weak(),
    );
    ui.add_space(4.0);
    if plan.steps.is_empty() {
        ui.label(RichText::new("Nothing to do.").weak());
        return None;
    }
    let mut select = None;
    egui::Grid::new(("purge-order", tab))
        .striped(true)
        .num_columns(4)
        .show(ui, |ui| {
            for (i, step) in plan.steps.iter().enumerate() {
                ui.label(RichText::new(format!("{}.", i + 1)).monospace().weak());
                let (tag, color, node) = match *step {
                    PurgeStep::Defer { edge } => ("DEFER", AMBER, graph.edges[edge].child),
                    PurgeStep::Update { edge, reason } => (
                        if reason == UpdateReason::CycleBreak {
                            "BREAK CYCLE"
                        } else {
                            "UPDATE"
                        },
                        BLUE,
                        graph.edges[edge].child,
                    ),
                    PurgeStep::Delete { node } => ("DELETE", RED, node),
                };
                chip(ui, tag, color);
                if ui
                    .selectable_label(selected == node, generator::step_label(graph, plan, i))
                    .clicked()
                {
                    select = Some(node);
                }
                match fresh.then(|| calc.impact.step_rows(plan, i)).flatten() {
                    Some(n) => ui.label(RichText::new(format!("{n} rows")).monospace()),
                    None => ui.label(""),
                };
                ui.end_row();
            }
        });
    select
}

impl ToolTab for CascadeDeleteTab {
    fn id(&self) -> TabId {
        self.id
    }

    fn title(&self) -> String {
        match &self.root {
            Some(t) => format!("Purge: {}", t.name),
            None => ToolKind::CascadeDelete.title().to_owned(),
        }
    }

    fn icon(&self) -> &'static str {
        ToolKind::CascadeDelete.icon()
    }

    fn badge(&self) -> TabBadge {
        TabBadge::Tool
    }

    fn tool_kind(&self) -> Option<ToolKind> {
        Some(ToolKind::CascadeDelete)
    }

    fn tooltip(&self) -> String {
        let mut t = ToolKind::CascadeDelete.title().to_owned();
        if let Some(r) = &self.root {
            t.push_str(&format!("\nRoot: {}.{}", r.schema, r.name));
        }
        if !self.filter.trim().is_empty() {
            t.push_str(&format!("\nWHERE {}", self.filter.trim()));
        }
        t
    }

    fn busy(&self) -> bool {
        !self.pending.is_empty()
    }

    fn holds_session(&self) -> bool {
        self.has_pending(|j| matches!(j, Job::Execute { .. }))
    }

    fn picks_table(&self) -> bool {
        true
    }

    fn current_table(&self) -> Option<&TableSummary> {
        self.root.as_ref()
    }

    fn table_locked(&self) -> Option<&'static str> {
        self.root_locked().then_some(
            "A scan, dry run or purge is running; cancel it or wait before changing the root table.",
        )
    }

    fn pick_table(&mut self, table: TableSummary, _app: &mut AppContext) {
        self.set_root(table);
    }

    fn ui(&mut self, ui: &mut Ui, app: &mut AppContext) {
        self.ctx = Some(ui.ctx().clone());
        if ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Enter)) {
            self.start_scan(app);
        }
        self.ensure_rows(app);

        egui::Panel::top(("purge-top", self.id))
            .frame(Frame::NONE.inner_margin(Margin {
                left: 0,
                right: 8,
                top: 0,
                bottom: 6,
            }))
            .show(ui, |ui| self.setup_bar(ui, app));
        if self.scan.is_some() {
            egui::Panel::bottom(("purge-drawer", self.id))
                .resizable(true)
                .default_size(280.0)
                .size_range(120.0..=900.0)
                .frame(Frame::NONE.inner_margin(Margin {
                    left: 0,
                    right: 8,
                    top: 6,
                    bottom: 4,
                }))
                .show(ui, |ui| self.drawer_ui(ui, app));
            egui::Panel::left(("purge-tree", self.id))
                .resizable(true)
                .default_size(480.0)
                .size_range(260.0..=1200.0)
                .show(ui, |ui| self.left_ui(ui, app));
            if self
                .rows
                .as_ref()
                .is_some_and(|r| r.table.inspected.is_some())
            {
                egui::Panel::right(("purge-inspector", self.id))
                    .resizable(true)
                    .default_size(340.0)
                    .size_range(220.0..=800.0)
                    .show(ui, |ui| {
                        if let Some(r) = &mut self.rows {
                            r.table.inspector(ui, app);
                        }
                    });
            }
        }
        egui::CentralPanel::default()
            .frame(Frame::NONE.inner_margin(Margin {
                left: 6,
                right: 8,
                top: 4,
                bottom: 0,
            }))
            .show(ui, |ui| self.central_ui(ui, app));
        self.sync_checks();
    }

    fn modals(&mut self, ctx: &egui::Context, app: &mut AppContext) {
        if self.confirm.is_some() {
            self.confirm_dialog(ctx, app);
        }
    }

    fn on_db_event(&mut self, event: &mut Option<DbEvent>, app: &mut AppContext) {
        let Some(DbEvent::PurgeFinished { tab, request, .. }) = event else {
            return;
        };
        if *tab != self.id {
            return;
        }
        let request = *request;
        let Some(DbEvent::PurgeFinished { result, .. }) = event.take() else {
            return;
        };
        let Some(pos) = self.pending.iter().position(|p| p.request == request) else {
            // Superseded or cleared by a disconnect.
            return;
        };
        let pending = self.pending.remove(pos);
        self.finish(pending, result.map(|b| *b), app);
    }

    fn on_connection(&mut self, change: ConnectionChange, _app: &mut AppContext) {
        match change {
            ConnectionChange::Connected => {}
            ConnectionChange::Disconnected => {
                let executing = self.holds_session();
                self.pending.clear();
                if executing && let Some(s) = &mut self.scan {
                    let plan = s.plan.clone();
                    let impact = s.calc.impact.clone();
                    s.executed = Some(RunView {
                        version: s.version,
                        plan,
                        impact,
                        result: Err("The connection closed while the purge was running. \
                                     Unless COMMIT had completed, PostgreSQL rolled the \
                                     transaction back. Scan again to see the current state."
                            .into()),
                    });
                    self.drawer = Drawer::Results;
                }
            }
            ConnectionChange::TargetChanged => {
                self.pending.clear();
                self.root = None;
                self.overrides.clear();
                self.clear_scan();
                self.error = None;
            }
        }
    }

    fn on_close(&mut self, app: &mut AppContext) {
        self.cancel_all(app);
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_stems_are_safe() {
        assert_eq!(file_stem("public.Order Items"), "public.Order_Items");
        assert_eq!(file_stem("../x"), "x");
        assert_eq!(file_stem("///"), "purge");
    }

    #[test]
    fn new_tab_requires_a_root_and_filter() {
        let tab = CascadeDeleteTab::new(1);
        assert_eq!(tab.title(), "Cascade Delete / Purge");
        assert!(tab.desired_rows().is_none());
        assert!(!tab.busy());
    }
}
