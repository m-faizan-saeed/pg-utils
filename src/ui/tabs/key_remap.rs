//! Safe key / value remapper.
//!
//! Click a table in the sidebar (or right-click it, *Open in Key
//! Remapper*): its single-column primary key (or a `UNIQUE` column) is
//! loaded with every column that references it through foreign keys,
//! transitively, and the number of referencing rows per value (read only,
//! see `db::remap`).
//!
//! An optional `WHERE` condition (run read only on the server, checked like
//! the purge filter) narrows the rows listed; *Renumber* / *Shift* change
//! the rows shown, or a `#` range of them, and never a row outside the
//! filter. Edit the new values in the mapping table (or use the helpers);
//! every row, shown or not, is validated as you type. The impact panel lists every referencing
//! column with its affected rows, the drawer shows the collision-safe script
//! (`sql::remap_generator`), a dry run (always rolled back) and, after a
//! confirmation, the real remap. The table is reloaded afterwards.

use std::any::Any;
use std::sync::Arc;
use std::time::Instant;

use egui::{Align, Color32, Id, Layout, Margin, RichText, ScrollArea, TextEdit, Ui};
use egui_extras::{Column, TableBuilder};

use super::{
    AMBER, AppContext, BLUE, ConnectionChange, GREEN, RED, SaveFile, TabBadge, TabId, ToolKind,
    ToolTab, chip, error_frame, warning_row,
};
use crate::db::remap::{RemapLoad, RemapOp, RemapRequest, RemapResponse};
use crate::db::{DbCommand, DbEvent};
use crate::model::TableSummary;
use crate::model::purge::{DryRunResult, SafetyWarning, Severity};
use crate::model::remap::{Identity, KeyCandidate, RefAction, RemapTarget};
use crate::sql::purge_generator::validate_filter;
use crate::sql::remap_generator::{
    self as generator, Phase, RemapEntry, RemapHeader, RemapScript, ScriptOptions, StatementKind,
    TmpStrategy, Validation, ValueSpec,
};
use crate::ui::tabs::column_reorder::fmt_duration;
use crate::ui::widgets::ScriptView;

const PURPLE: Color32 = Color32::from_rgb(0xa0, 0x70, 0xe0);
const GREY: Color32 = Color32::from_rgb(0x90, 0x90, 0x98);
const DANGER: Color32 = Color32::from_rgb(0xb0, 0x30, 0x30);
const ROW_HEIGHT: f32 = 24.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Job {
    Load,
    /// The rows matching the `WHERE` filter.
    Scope,
    DryRun {
        version: u64,
    },
    Execute {
        version: u64,
    },
}

impl Job {
    fn describe(self) -> &'static str {
        match self {
            Self::Load => "Loading the key and its references",
            Self::Scope => "Applying the WHERE filter",
            Self::DryRun { .. } => "Dry run (rolled back)",
            Self::Execute { .. } => "Remapping",
        }
    }
}

struct Pending {
    request: u64,
    job: Job,
    started: Instant,
}

/// The script for one state of the editor.
struct Built {
    key: (u64, TmpStrategy, bool),
    result: Result<BuiltScript, String>,
}

struct BuiltScript {
    entries: Vec<RemapEntry>,
    script: Arc<RemapScript>,
    view: ScriptView,
}

/// The loaded target and the user's edits.
struct Editor {
    target: RemapTarget,
    spec: ValueSpec,
    /// New value per row (starts as the current value).
    inputs: Vec<String>,
    /// Bumped on every edit.
    version: u64,
    validation: Validation,
    /// Per row: matches the `WHERE` filter (`None`: no filter, every row).
    scope: Option<Vec<bool>>,
    /// Bumped when `scope` changes.
    scope_gen: u64,
    /// Rows shown, in key order, for one state of the edits and options.
    view: Option<(ViewKey, Vec<usize>)>,
    built: Option<Built>,
    dry_run: Option<(u64, DryRunResult)>,
}

impl Editor {
    fn new(target: RemapTarget) -> Self {
        let spec = ValueSpec::of(&target);
        let inputs: Vec<String> = target
            .rows
            .iter()
            .map(|r| r.value.clone().unwrap_or_default())
            .collect();
        let validation = generator::validate(&spec, &target.rows, &inputs);
        Self {
            target,
            spec,
            inputs,
            version: 0,
            validation,
            scope: None,
            scope_gen: 0,
            view: None,
            built: None,
            dry_run: None,
        }
    }

    fn edited(&mut self) {
        self.version += 1;
        self.validation = generator::validate(&self.spec, &self.target.rows, &self.inputs);
    }

    /// Mark the rows whose key is in `keys` (`None`: drop the filter).
    fn set_scope(&mut self, keys: Option<Vec<String>>) {
        self.scope = keys.map(|keys| {
            let keys: std::collections::HashSet<String> = keys.into_iter().collect();
            self.target
                .rows
                .iter()
                .map(|r| r.value.as_ref().is_some_and(|v| keys.contains(v)))
                .collect()
        });
        self.scope_gen += 1;
    }

    fn in_scope(&self, i: usize) -> bool {
        self.scope.as_ref().is_none_or(|s| s[i])
    }

    fn scoped_rows(&self) -> usize {
        self.scope
            .as_ref()
            .map_or(self.target.rows.len(), |s| s.iter().filter(|&&m| m).count())
    }

    /// Rows shown in the mapping table, in key order.
    fn view(&mut self, o: &ViewOptions) -> &[usize] {
        let key = (
            self.version,
            self.scope_gen,
            o.filter.clone(),
            o.changed_only,
            o.outside,
        );
        if self.view.as_ref().map(|(k, _)| k) != Some(&key) {
            let rows: Vec<usize> = (0..self.target.rows.len())
                .filter(|&i| o.outside || self.in_scope(i))
                .filter(|&i| !o.changed_only || self.validation.rows[i].changed)
                .filter(|&i| {
                    if o.filter.is_empty() {
                        return true;
                    }
                    let r = &self.target.rows[i];
                    r.value
                        .iter()
                        .chain(r.context.iter().flatten())
                        .chain(std::iter::once(&self.inputs[i]))
                        .any(|s| s.to_lowercase().contains(&o.filter))
                })
                .collect();
            self.view = Some((key, rows));
        }
        self.view.as_ref().map_or(&[], |(_, v)| v.as_slice())
    }

    /// The rows Renumber / Shift change: the shown rows (positions
    /// `from..=to` of them, 1-based, with a range) inside the `WHERE`
    /// filter.
    fn targets(&mut self, o: &ViewOptions, range: Option<(usize, usize)>) -> Vec<usize> {
        let view = self.view(o).to_vec();
        let (lo, hi) = range.map_or((0, view.len()), |(a, b)| {
            let lo = a.saturating_sub(1).min(view.len());
            (lo, b.clamp(lo, view.len()))
        });
        view[lo..hi]
            .iter()
            .copied()
            .filter(|&i| self.in_scope(i))
            .collect()
    }

    /// Changed rows of column `col` (target: changed keys; referencing
    /// column: rows referencing a changed key).
    fn affected(&self, col: usize) -> u64 {
        if col == 0 {
            return self.validation.changed as u64;
        }
        self.target
            .rows
            .iter()
            .zip(&self.validation.rows)
            .filter(|(_, c)| c.changed)
            .filter_map(|(r, _)| r.value.as_deref())
            .map(|v| self.target.refs_of(col, v))
            .sum()
    }

    fn child_rows(&self) -> u64 {
        (1..self.target.columns.len())
            .map(|c| self.affected(c))
            .sum()
    }

    /// Tables with at least one affected row besides the target's key.
    fn child_tables(&self) -> usize {
        let mut oids: Vec<u32> = (1..self.target.columns.len())
            .filter(|&c| self.affected(c) > 0)
            .map(|c| self.target.columns[c].oid)
            .collect();
        oids.sort_unstable();
        oids.dedup();
        oids.len()
    }
}

/// (edit version, scope generation, text filter, changed only, outside).
type ViewKey = (u64, u64, String, bool, bool);

/// What the mapping table shows.
struct ViewOptions {
    /// Lower-cased text filter.
    filter: String,
    changed_only: bool,
    /// Also rows outside the `WHERE` filter.
    outside: bool,
}

/// A right-click on a row's `#`.
#[derive(Clone, Copy)]
enum RangeAction {
    From(usize),
    To(usize),
    Only(usize),
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Drawer {
    Script,
    DryRun,
    Result,
}

/// A table / column switch waiting for "discard edits?".
struct Switch {
    table: TableSummary,
    column: Option<String>,
}

/// The last real run (kept across the reload that follows it).
struct Executed {
    result: DryRunResult,
    script: Arc<RemapScript>,
    summary: String,
}

pub struct KeyRemapTab {
    id: TabId,
    ctx: Option<egui::Context>,
    table: Option<TableSummary>,
    /// Column asked for; `None`: the primary key (or first unique column).
    column: Option<String>,
    pending: Vec<Pending>,
    error: Option<String>,
    candidates: Vec<KeyCandidate>,
    editor: Option<Editor>,
    filter: String,
    changed_only: bool,
    start: i64,
    step: i64,
    offset: i64,
    /// `None`: automatic ([`TmpStrategy::default_for`]).
    strategy: Option<TmpStrategy>,
    resync: bool,
    drawer: Drawer,
    confirm: Option<bool>,
    switch: Option<Switch>,
    executed: Option<Executed>,
    helper_error: Option<String>,
    /// The `WHERE` condition being typed.
    where_text: String,
    /// The condition the editor's scope was computed with (`None`: every row).
    where_applied: Option<String>,
    /// The condition of the running scope request.
    where_requested: Option<String>,
    where_error: Option<String>,
    /// Also list the rows outside the `WHERE` filter.
    show_outside: bool,
    /// Helpers change shown rows `#from..=#to` only (1-based).
    range: Option<(usize, usize)>,
}

impl KeyRemapTab {
    pub fn new(id: TabId) -> Self {
        Self {
            id,
            ctx: None,
            table: None,
            column: None,
            pending: Vec::new(),
            error: None,
            candidates: Vec::new(),
            editor: None,
            filter: String::new(),
            changed_only: false,
            start: 1,
            step: 1,
            offset: -1,
            strategy: None,
            resync: true,
            drawer: Drawer::Script,
            confirm: None,
            switch: None,
            executed: None,
            helper_error: None,
            where_text: String::new(),
            where_applied: None,
            where_requested: None,
            where_error: None,
            show_outside: false,
            range: None,
        }
    }

    /// Start with `table` (sidebar "Open in Key Remapper"); loaded once
    /// connected.
    pub fn preselect(&mut self, table: TableSummary, app: &mut AppContext) {
        self.set_table(table, None, app);
    }

    fn set_table(&mut self, table: TableSummary, column: Option<String>, app: &mut AppContext) {
        let same = self.table.as_ref() == Some(&table);
        self.table = Some(table);
        self.column = column;
        self.editor = None;
        self.error = None;
        self.confirm = None;
        self.helper_error = None;
        if !same {
            self.candidates.clear();
            self.executed = None;
            self.filter.clear();
            self.strategy = None;
            // The condition is about the old table's columns.
            self.cancel(app, Job::Scope);
            self.where_text.clear();
            self.where_applied = None;
            self.where_requested = None;
            self.where_error = None;
            self.show_outside = false;
            self.range = None;
        }
        self.load(app);
    }

    fn has_pending(&self, f: impl Fn(Job) -> bool) -> bool {
        self.pending.iter().any(|p| f(p.job))
    }

    fn running_script(&self) -> bool {
        self.has_pending(|j| matches!(j, Job::DryRun { .. } | Job::Execute { .. }))
    }

    fn send(&mut self, app: &mut AppContext, op: RemapOp, job: Job) {
        let request = app.next_id();
        app.db.send(DbCommand::Remap(Box::new(RemapRequest {
            tab: self.id,
            request,
            op,
        })));
        self.pending.push(Pending {
            request,
            job,
            started: Instant::now(),
        });
    }

    /// Cancel the running `job`s.
    fn cancel(&mut self, app: &mut AppContext, job: Job) {
        for p in self.pending.iter().filter(|p| p.job == job) {
            app.db.cancel_query(p.request);
        }
        self.pending.retain(|p| p.job != job);
    }

    fn load(&mut self, app: &mut AppContext) {
        if self.table.is_none() || app.connected().is_none() {
            return;
        }
        // A newer load supersedes the running one (and the load brings the
        // scope of the applied filter with it).
        self.cancel(app, Job::Load);
        self.cancel(app, Job::Scope);
        self.where_requested = None;
        let Some(t) = &self.table else { return };
        let op = RemapOp::Load {
            schema: t.schema.clone(),
            table: t.name.clone(),
            column: self.column.clone(),
            filter: self.where_applied.clone(),
        };
        self.send(app, op, Job::Load);
    }

    /// Apply the typed `WHERE` condition (an empty one clears the filter).
    fn apply_where(&mut self, app: &mut AppContext) {
        let text = self.where_text.trim().to_owned();
        if text.is_empty() {
            self.clear_where(app);
            return;
        }
        if let Err(e) = validate_filter(&text) {
            self.where_error = Some(format!("Invalid filter: {e}"));
            return;
        }
        if app.connected().is_none() {
            self.where_error = Some("Not connected.".into());
            return;
        }
        let (Some(t), Some(e)) = (&self.table, &self.editor) else {
            return;
        };
        let op = RemapOp::Scope {
            schema: t.schema.clone(),
            table: t.name.clone(),
            column: e.target.target().column.clone(),
            filter: text.clone(),
        };
        self.cancel(app, Job::Scope);
        self.where_error = None;
        self.where_requested = Some(text);
        self.send(app, op, Job::Scope);
    }

    fn clear_where(&mut self, app: &mut AppContext) {
        self.cancel(app, Job::Scope);
        self.where_text.clear();
        self.where_applied = None;
        self.where_requested = None;
        self.where_error = None;
        self.show_outside = false;
        if let Some(e) = &mut self.editor {
            e.set_scope(None);
        }
    }

    fn view_options(&self) -> ViewOptions {
        ViewOptions {
            filter: self.filter.trim().to_lowercase(),
            changed_only: self.changed_only,
            outside: self.show_outside || self.where_applied.is_none(),
        }
    }

    fn dirty_edits(&self) -> bool {
        self.editor
            .as_ref()
            .is_some_and(|e| e.validation.changed > 0)
    }

    /// Switch table or column, asking first when there are edits.
    fn request_switch(
        &mut self,
        table: TableSummary,
        column: Option<String>,
        app: &mut AppContext,
    ) {
        if self.dirty_edits() {
            self.switch = Some(Switch { table, column });
        } else {
            self.set_table(table, column, app);
        }
    }

    fn strategy(&self) -> TmpStrategy {
        self.strategy.unwrap_or_else(|| {
            self.editor.as_ref().map_or(TmpStrategy::BelowMin, |e| {
                TmpStrategy::default_for(&e.target)
            })
        })
    }

    /// (Re)build the script when the edits or options changed.
    fn ensure_script(&mut self, app: &AppContext) {
        let strategy = self.strategy();
        let resync = self.resync;
        let Some(e) = &mut self.editor else { return };
        let key = (e.version, strategy, resync);
        if e.built.as_ref().is_some_and(|b| b.key == key) {
            return;
        }
        let result = if e.validation.errors > 0 {
            Err(format!(
                "{} row(s) have invalid new values; fix them to generate the script.",
                e.validation.errors
            ))
        } else if e.validation.changed == 0 {
            Err("No value changes yet: edit a New Value, or use Renumber / Shift.".into())
        } else {
            let map = generator::mapping(&e.target.rows, &e.validation);
            let used = generator::used_values(&e.target, &e.validation);
            generator::entries(&e.spec, strategy, &map, &used).map(|entries| {
                let script = generator::script(
                    &e.target,
                    &entries,
                    ScriptOptions {
                        resync_sequence: resync,
                    },
                );
                let header = RemapHeader {
                    database: database_label(app),
                    generated: jiff::Zoned::now()
                        .strftime("%Y-%m-%d %H:%M:%S %Z")
                        .to_string(),
                };
                let text = script.render(&e.target, &entries, &header);
                BuiltScript {
                    entries,
                    script: Arc::new(script),
                    view: ScriptView::new(text),
                }
            })
        };
        e.built = Some(Built { key, result });
    }

    fn script(&self) -> Option<&BuiltScript> {
        self.editor
            .as_ref()
            .and_then(|e| e.built.as_ref())
            .and_then(|b| b.result.as_ref().ok())
    }

    /// Why the script can't run now, if it can't.
    fn run_blocker(&self, app: &AppContext) -> Option<String> {
        if app.connected().is_none() {
            return Some("not connected".into());
        }
        let e = self.editor.as_ref()?;
        if self.running_script() {
            return Some("a dry run or remap is running".into());
        }
        if self.has_pending(|j| j == Job::Load) {
            return Some("the table is being loaded".into());
        }
        if e.validation.errors > 0 {
            return Some(format!("{} invalid new value(s)", e.validation.errors));
        }
        if e.validation.changed == 0 {
            return Some("no value changes".into());
        }
        match e.built.as_ref().map(|b| &b.result) {
            Some(Ok(_)) => None,
            Some(Err(why)) => Some(why.clone()),
            None => Some("the script is not ready".into()),
        }
    }

    fn dry_run(&mut self, app: &mut AppContext) {
        if self.run_blocker(app).is_some() {
            return;
        }
        let (Some(e), Some(s)) = (&self.editor, self.script()) else {
            return;
        };
        let version = e.version;
        let op = RemapOp::Run {
            script: s.script.clone(),
            commit: false,
        };
        self.send(app, op, Job::DryRun { version });
        self.drawer = Drawer::DryRun;
    }

    fn execute(&mut self, app: &mut AppContext) {
        if self.run_blocker(app).is_some() {
            return;
        }
        let (Some(e), Some(s)) = (&self.editor, self.script()) else {
            return;
        };
        let version = e.version;
        let script = s.script.clone();
        self.executed = Some(Executed {
            result: DryRunResult {
                committed: false,
                statements: Vec::new(),
                error: None,
                elapsed: Default::default(),
            },
            script: script.clone(),
            summary: summary(e, script.resyncs_sequence),
        });
        self.send(
            app,
            RemapOp::Run {
                script,
                commit: true,
            },
            Job::Execute { version },
        );
        self.drawer = Drawer::Result;
    }

    fn finish(
        &mut self,
        pending: Pending,
        result: Result<RemapResponse, String>,
        app: &mut AppContext,
    ) {
        match (pending.job, result) {
            (Job::Load, Ok(RemapResponse::Loaded(load))) => {
                let RemapLoad {
                    candidates,
                    target,
                    scope,
                } = *load;
                self.candidates = candidates;
                self.error = None;
                match target {
                    Some(t) => {
                        self.column = Some(t.target().column.clone());
                        let mut editor = Editor::new(t);
                        match scope {
                            Some(Ok(keys)) => editor.set_scope(Some(keys)),
                            Some(Err(err)) => {
                                self.where_applied = None;
                                self.where_error = Some(err);
                            }
                            None => self.where_applied = None,
                        }
                        self.editor = Some(editor);
                    }
                    None => {
                        self.editor = None;
                        self.error = Some(if self.candidates.is_empty() {
                            "This table has no single-column primary key or UNIQUE column \
                             to remap."
                                .into()
                        } else {
                            "None of this table's key columns has a supported type \
                             (smallint, integer, bigint, text, varchar, uuid)."
                                .into()
                        });
                    }
                }
            }
            (Job::Load, Err(e)) => {
                self.editor = None;
                self.error = Some(e);
            }
            (Job::Scope, Ok(RemapResponse::Scoped(keys))) => {
                self.where_applied = self.where_requested.take();
                self.where_error = None;
                if let Some(e) = &mut self.editor {
                    e.set_scope(Some(keys));
                }
            }
            (Job::Scope, Err(err)) => {
                self.where_requested = None;
                self.where_error = Some(err);
            }
            (Job::DryRun { version }, Ok(RemapResponse::Ran(r))) => {
                if let Some(e) = &mut self.editor {
                    e.dry_run = Some((version, r));
                }
            }
            (Job::DryRun { version }, Err(err)) => {
                if let Some(e) = &mut self.editor {
                    e.dry_run = Some((
                        version,
                        DryRunResult {
                            committed: false,
                            statements: Vec::new(),
                            error: Some(err),
                            elapsed: pending.started.elapsed(),
                        },
                    ));
                }
            }
            (Job::Execute { .. }, result) => {
                let r = match result {
                    Ok(RemapResponse::Ran(r)) => r,
                    Ok(_) => return,
                    Err(err) => DryRunResult {
                        committed: false,
                        statements: Vec::new(),
                        error: Some(err),
                        elapsed: pending.started.elapsed(),
                    },
                };
                let ok = r.committed && r.error.is_none();
                if let Some(x) = &mut self.executed {
                    x.result = r;
                }
                if ok {
                    app.toasts
                        .success("Remap committed; the table was reloaded with the new values");
                    // Show the new values.
                    self.editor = None;
                    self.load(app);
                } else {
                    app.toasts
                        .error("The remap failed and was rolled back; nothing changed");
                }
                self.drawer = Drawer::Result;
            }
            (_, Ok(_)) => {}
        }
    }

    // ---- UI: setup bar ------------------------------------------------------------

    fn setup_bar(&mut self, ui: &mut Ui, app: &mut AppContext) {
        let mut switch_column = None;
        let mut reload = false;
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Table").strong());
            match &self.table {
                Some(t) => {
                    ui.label(RichText::new(format!("{}.{}", t.schema, t.name)).monospace());
                }
                None => {
                    ui.label(RichText::new("click a table in the sidebar").weak());
                }
            }
            if self.table.is_some() {
                ui.separator();
                ui.label("Column");
                let current = self.column.clone().unwrap_or_else(|| "…".into());
                let locked = self.running_script();
                ui.add_enabled_ui(!locked && !self.candidates.is_empty(), |ui| {
                    egui::ComboBox::from_id_salt(("remap-column", self.id))
                        .selected_text(current)
                        .width(220.0)
                        .show_ui(ui, |ui| {
                            for c in &self.candidates {
                                let text = format!(
                                    "{}  ({}, {})",
                                    c.column,
                                    if c.primary { "PRIMARY KEY" } else { "UNIQUE" },
                                    c.type_sql
                                );
                                let response = ui.add_enabled(
                                    c.unsupported.is_none(),
                                    egui::Button::selectable(
                                        self.column.as_deref() == Some(&c.column),
                                        text,
                                    ),
                                );
                                let response = match &c.unsupported {
                                    Some(why) => response.on_disabled_hover_text(why),
                                    None => response.on_hover_text(format!(
                                        "Constraint / index: {}",
                                        c.constraint
                                    )),
                                };
                                if response.clicked() && self.column.as_deref() != Some(&c.column) {
                                    switch_column = Some(c.column.clone());
                                }
                            }
                        });
                });
                if ui
                    .add_enabled(
                        app.connected().is_some() && !self.running_script(),
                        egui::Button::new("⟳ Reload"),
                    )
                    .on_hover_text("Read the rows and reference counts again (discards edits)")
                    .clicked()
                {
                    reload = true;
                }
            }
            if let Some(p) = self.pending.iter().find(|p| p.job == Job::Load) {
                ui.separator();
                ui.spinner();
                ui.label(format!(
                    "{}… {}",
                    p.job.describe(),
                    fmt_duration(p.started.elapsed())
                ));
            }
        });
        if let Some(e) = &self.editor {
            ui.horizontal_wrapped(|ui| {
                let t = &e.target;
                let tables = t.tables().len().saturating_sub(1);
                ui.label(
                    RichText::new(format!(
                        "{} row(s) · {} referencing column(s) in {} other table(s){} · \
                         {} foreign key(s)",
                        t.rows.len(),
                        t.columns.len() - 1,
                        tables,
                        if t.fks.iter().any(|f| f.self_reference(t)) {
                            " + self"
                        } else {
                            ""
                        },
                        t.fks.len()
                    ))
                    .weak(),
                );
                ui.separator();
                let v = &e.validation;
                if v.changed > 0 {
                    chip(ui, &format!("{} CHANGED", v.changed), BLUE);
                }
                if v.errors > 0 {
                    chip(ui, &format!("{} INVALID", v.errors), RED);
                } else if v.changed > 0 {
                    chip(ui, "VALID", GREEN);
                }
                if self.where_applied.is_some() {
                    chip(
                        ui,
                        &format!("WHERE: {} OF {}", e.scoped_rows(), e.target.rows.len()),
                        PURPLE,
                    )
                    .on_hover_text("Rows matching the WHERE filter, of all rows");
                }
            });
        }
        let mut where_action = None;
        if self.editor.is_some() {
            where_action = self.where_bar(ui, app);
        }
        match where_action {
            Some(true) => self.apply_where(app),
            Some(false) => self.clear_where(app),
            None => {}
        }
        if let Some(c) = switch_column
            && let Some(t) = self.table.clone()
        {
            self.request_switch(t, Some(c), app);
        }
        if reload && let Some(t) = self.table.clone() {
            let column = self.column.clone();
            self.request_switch(t, column, app);
        }
    }

    /// The `WHERE` filter row: `Some(true)` to apply, `Some(false)` to clear.
    fn where_bar(&mut self, ui: &mut Ui, app: &AppContext) -> Option<bool> {
        let mut action = None;
        let locked = self.running_script();
        let connected = app.connected().is_some();
        let scoping = self.pending.iter().find(|p| p.job == Job::Scope);
        let spinner = scoping.map(|p| fmt_duration(p.started.elapsed()));
        let applied = self.where_applied.clone().unwrap_or_default();
        let typed = self.where_text.trim().to_owned();
        let stale = typed != applied && self.where_requested.as_deref() != Some(typed.as_str());
        ui.horizontal(|ui| {
            ui.label(RichText::new("WHERE").strong().monospace())
                .on_hover_text(
                    "Optional: work on the rows matching a condition on this table, as in the \
                     purge tool. It runs read only on the server; column names refer to the \
                     table. Only the matching rows are listed, and Renumber / Shift change \
                     nothing outside them. Every row still counts for the duplicate checks.",
                );
            let width = (ui.available_width() - 330.0).max(200.0);
            let edit = ui.add_enabled(
                !locked,
                TextEdit::singleline(&mut self.where_text)
                    .font(egui::TextStyle::Monospace)
                    .hint_text("id >= 4 AND tenant = 1   (Enter to apply)")
                    .desired_width(width),
            );
            if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                action = Some(true);
            }
            if ui
                .add_enabled(!locked && connected, egui::Button::new("▶ Apply"))
                .on_hover_text("List only the rows matching the condition")
                .clicked()
            {
                action = Some(true);
            }
            if ui
                .add_enabled(
                    !locked && (self.where_applied.is_some() || !self.where_text.is_empty()),
                    egui::Button::new("✖ Clear"),
                )
                .on_hover_text("Drop the filter and list every row (keeps the edits)")
                .clicked()
            {
                action = Some(false);
            }
            if let Some(elapsed) = &spinner {
                ui.spinner();
                ui.label(RichText::new(format!("filtering… {elapsed}")).weak());
            } else if stale && !(typed.is_empty() && applied.is_empty()) {
                ui.label(RichText::new("not applied yet").color(AMBER))
                    .on_hover_text(if applied.is_empty() {
                        "Press Enter or Apply to filter the rows".to_owned()
                    } else {
                        format!("Applied: {applied}")
                    });
            }
        });
        if let Some(err) = &self.where_error {
            ui.label(RichText::new(format!("⚠ {err}")).color(RED));
        }
        action
    }

    // ---- UI: mapping editor ----------------------------------------------------------

    fn toolbar(&mut self, ui: &mut Ui) {
        let locked = self.running_script();
        let opts = self.view_options();
        let scoped = self.where_applied.is_some();
        let id = self.id;
        let Some(e) = &mut self.editor else { return };
        let integer = e.spec.kind.is_integer();
        let shown = e.view(&opts).len();
        if let Some((a, b)) = &mut self.range {
            let n = shown.max(1);
            *a = (*a).clamp(1, n);
            *b = (*b).clamp(*a, n);
        }
        let targets = e.targets(&opts, self.range);
        let mut edited = false;
        ui.add_enabled_ui(!locked, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled_ui(integer, |ui| {
                    if ui
                        .button("Renumber sequentially")
                        .on_hover_text(
                            "Give the rows under \"Apply to\" start, start + step, ... in the \
                             order of their current value (3, 4, 5 becomes 1, 2, 3)",
                        )
                        .on_disabled_hover_text("Integer columns only")
                        .clicked()
                    {
                        match generator::renumber(
                            &e.spec,
                            &e.target.rows,
                            &targets,
                            self.start,
                            self.step,
                        ) {
                            Ok(values) if values.is_empty() => {
                                self.helper_error = Some("No rows to apply to.".into());
                            }
                            Ok(values) => {
                                for (i, v) in values {
                                    e.inputs[i] = v;
                                }
                                edited = true;
                                self.helper_error = None;
                            }
                            Err(err) => self.helper_error = Some(err),
                        }
                    }
                    ui.label("from");
                    ui.add(egui::DragValue::new(&mut self.start).speed(1));
                    ui.label("step");
                    ui.add(egui::DragValue::new(&mut self.step).speed(1));
                    ui.separator();
                    if ui
                        .button("Shift by")
                        .on_hover_text(
                            "Add the offset to the new values of the rows under \"Apply to\" \
                             (+1 from row #4 on opens a gap at #4)",
                        )
                        .on_disabled_hover_text("Integer columns only")
                        .clicked()
                    {
                        if targets.is_empty() {
                            self.helper_error = Some("No rows to apply to.".into());
                        } else {
                            generator::shift(&mut e.inputs, &targets, self.offset);
                            edited = true;
                            self.helper_error = None;
                        }
                    }
                    ui.add(egui::DragValue::new(&mut self.offset).speed(1));
                    ui.separator();
                    ui.label("Apply to");
                    let selected = match self.range {
                        None if scoped => "shown rows in WHERE",
                        None => "all shown rows",
                        Some(_) => "rows # … to # …",
                    };
                    egui::ComboBox::from_id_salt(("remap-apply", id))
                        .selected_text(selected)
                        .show_ui(ui, |ui| {
                            if ui
                                .add(egui::Button::selectable(
                                    self.range.is_none(),
                                    "All shown rows",
                                ))
                                .clicked()
                            {
                                self.range = None;
                            }
                            if ui
                                .add(egui::Button::selectable(
                                    self.range.is_some(),
                                    "Rows # … to # … (a range)",
                                ))
                                .clicked()
                                && self.range.is_none()
                            {
                                self.range = Some((1, shown.max(1)));
                            }
                        })
                        .response
                        .on_hover_text(
                            "The rows Renumber and Shift change: the rows listed (after the \
                             WHERE filter, the text filter and Show changed only), or a range of \
                             their # numbers. Right-click a row's # to start or end the range \
                             there. Rows outside the WHERE filter are never changed.",
                        );
                    if let Some((a, b)) = &mut self.range {
                        let n = shown.max(1);
                        ui.label("#");
                        ui.add(egui::DragValue::new(a).range(1..=n).speed(0.2));
                        ui.label("to #");
                        let lo = *a;
                        ui.add(egui::DragValue::new(b).range(lo..=n).speed(0.2));
                        if ui
                            .small_button("end")
                            .on_hover_text("Up to the last shown row")
                            .clicked()
                        {
                            *b = n;
                        }
                    }
                    ui.label(RichText::new(format!("({} row(s))", targets.len())).weak());
                });
                ui.separator();
                if ui
                    .add_enabled(e.validation.changed > 0, egui::Button::new("↺ Reset All"))
                    .on_hover_text("Set every new value back to the current value (all rows)")
                    .clicked()
                {
                    for (input, r) in e.inputs.iter_mut().zip(&e.target.rows) {
                        *input = r.value.clone().unwrap_or_default();
                    }
                    edited = true;
                    self.helper_error = None;
                }
                ui.checkbox(&mut self.changed_only, "Show changed only");
                if scoped {
                    ui.checkbox(&mut self.show_outside, "Show rows outside WHERE")
                        .on_hover_text(
                            "List the other rows too (dimmed). The helpers still change only \
                             the rows matching the filter.",
                        );
                }
                ui.add(
                    TextEdit::singleline(&mut self.filter)
                        .hint_text("🔍 Filter rows")
                        .desired_width(180.0),
                );
            });
        });
        if edited {
            e.edited();
        }
        if let Some(err) = &self.helper_error {
            ui.label(RichText::new(err).color(RED));
        }
    }

    fn mapping_table(&mut self, ui: &mut Ui) {
        let locked = self.running_script();
        let id = self.id;
        let opts = self.view_options();
        let range = self.range;
        let Some(e) = &mut self.editor else { return };
        let view = e.view(&opts).to_vec();
        let (range_lo, range_hi) = range.unwrap_or((0, 0));
        let hidden_errors = e.validation.errors
            - view
                .iter()
                .filter(|&&i| e.validation.rows[i].error.is_some())
                .count();
        let mut reveal = false;
        if hidden_errors > 0 {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!(
                        "⚠ {hidden_errors} invalid row(s) are not listed (filtered out)."
                    ))
                    .color(RED),
                );
                if ui.small_button("Show them").clicked() {
                    reveal = true;
                }
            });
        }
        let mut range_action = None;
        if view.is_empty() {
            ui.label(RichText::new("No rows to show.").weak());
        } else {
            range_action = Self::mapping_rows(ui, e, &view, locked, id, (range_lo, range_hi));
        }
        if reveal {
            self.filter.clear();
            self.changed_only = false;
            self.show_outside = true;
        }
        if let Some(a) = range_action {
            let n = view.len().max(1);
            self.range = match (a, self.range) {
                (RangeAction::All, _) => None,
                (RangeAction::From(p), _) => Some((p, n)),
                (RangeAction::To(p), Some((from, _))) => Some((from.min(p), p)),
                (RangeAction::To(p), None) => Some((1, p)),
                (RangeAction::Only(p), _) => Some((p, p)),
            };
        }
    }

    /// The mapping table's rows; returns a range picked from a row's `#`
    /// context menu.
    fn mapping_rows(
        ui: &mut Ui,
        e: &mut Editor,
        view: &[usize],
        locked: bool,
        id: TabId,
        (range_lo, range_hi): (usize, usize),
    ) -> Option<RangeAction> {
        let dark = ui.visuals().dark_mode;
        let error_tint = RED.gamma_multiply(if dark { 0.18 } else { 0.12 });
        let changed_tint = AMBER.gamma_multiply(if dark { 0.22 } else { 0.18 });
        let range_tint = BLUE.gamma_multiply(if dark { 0.35 } else { 0.25 });
        let outside_tint = GREY.gamma_multiply(if dark { 0.15 } else { 0.12 });
        let mut range_action = None;
        let mut edited = false;
        let context = e.target.context_names.clone();
        let mut builder = TableBuilder::new(ui)
            .id_salt(("remap-map", id))
            .striped(true)
            .resizable(true)
            .cell_layout(Layout::left_to_right(Align::Center))
            .auto_shrink([false, false])
            .min_scrolled_height(0.0)
            .column(Column::initial(52.0).at_least(36.0))
            .column(Column::initial(140.0).at_least(60.0).clip(true))
            .column(Column::initial(170.0).at_least(80.0));
        for _ in &context {
            builder = builder.column(Column::initial(150.0).at_least(50.0).clip(true));
        }
        builder = builder
            .column(Column::initial(90.0).at_least(60.0))
            .column(Column::remainder().at_least(120.0).clip(true));
        builder
            .header(26.0, |mut header| {
                header.col(|ui| {
                    ui.strong("#").on_hover_text(
                        "Position in the list. Right-click a row's # to make Renumber / Shift \
                         apply from or up to that row.",
                    );
                });
                header.col(|ui| {
                    ui.strong("Current Value");
                });
                header.col(|ui| {
                    ui.strong("New Value");
                });
                for c in &context {
                    header.col(|ui| {
                        ui.label(RichText::new(c).strong().color(GREY));
                    });
                }
                header.col(|ui| {
                    ui.strong("References").on_hover_text(
                        "Rows referencing the value through foreign keys (all referencing \
                         columns, including indirect ones)",
                    );
                });
                header.col(|ui| {
                    ui.strong("Status");
                });
            })
            .body(|body| {
                body.rows(ROW_HEIGHT, view.len(), |mut row| {
                    let pos = row.index() + 1;
                    let i = view[row.index()];
                    let inside = e.in_scope(i);
                    let r = &e.target.rows[i];
                    let check = &e.validation.rows[i];
                    let bad = check.error.is_some();
                    let paint = |ui: &mut Ui| {
                        if bad {
                            ui.painter().rect_filled(ui.max_rect(), 0.0, error_tint);
                        } else if !inside {
                            ui.painter().rect_filled(ui.max_rect(), 0.0, outside_tint);
                        }
                    };
                    row.col(|ui| {
                        paint(ui);
                        if inside && (range_lo..=range_hi).contains(&pos) {
                            ui.painter().rect_filled(ui.max_rect(), 0.0, range_tint);
                        }
                        let number = RichText::new(pos.to_string()).monospace();
                        let response = ui.add(
                            egui::Label::new(if inside {
                                number.weak()
                            } else {
                                number.weak().italics()
                            })
                            .sense(egui::Sense::click()),
                        );
                        response.context_menu(|ui| {
                            for (text, action) in [
                                ("Apply helpers from this row on", RangeAction::From(pos)),
                                ("Apply helpers up to this row", RangeAction::To(pos)),
                                ("Apply helpers to this row only", RangeAction::Only(pos)),
                                ("Apply helpers to all shown rows", RangeAction::All),
                            ] {
                                if ui.button(text).clicked() {
                                    range_action = Some(action);
                                    ui.close();
                                }
                            }
                        });
                    });
                    row.col(|ui| {
                        paint(ui);
                        match &r.value {
                            Some(v) => {
                                ui.label(RichText::new(v).monospace());
                            }
                            None => {
                                ui.label(RichText::new("NULL").italics().weak());
                            }
                        }
                    });
                    row.col(|ui| {
                        paint(ui);
                        if r.value.is_none() {
                            ui.label(RichText::new("not remapped").small().weak())
                                .on_hover_text("NULL keys reference nothing");
                            return;
                        }
                        if check.changed && !bad {
                            ui.painter().rect_filled(ui.max_rect(), 0.0, changed_tint);
                        }
                        let response = ui.add_enabled(
                            !locked,
                            TextEdit::singleline(&mut e.inputs[i])
                                .font(egui::TextStyle::Monospace)
                                .desired_width(f32::INFINITY),
                        );
                        if response.changed() {
                            edited = true;
                        }
                    });
                    for c in &r.context {
                        row.col(|ui| {
                            paint(ui);
                            match c {
                                Some(t) => {
                                    ui.add(egui::Label::new(t).truncate());
                                }
                                None => {
                                    ui.label(RichText::new("NULL").italics().weak());
                                }
                            }
                        });
                    }
                    row.col(|ui| {
                        paint(ui);
                        let Some(v) = &r.value else { return };
                        let total = e.target.total_refs(v);
                        let label = ui.label(
                            RichText::new(total.to_string())
                                .monospace()
                                .color(if total == 0 { GREY } else { BLUE }),
                        );
                        if total > 0 {
                            let lines: Vec<String> = (1..e.target.columns.len())
                                .filter_map(|c| {
                                    let n = e.target.refs_of(c, v);
                                    (n > 0).then(|| {
                                        format!("{n:>8}  {}", e.target.columns[c].display())
                                    })
                                })
                                .collect();
                            label.on_hover_text(RichText::new(lines.join("\n")).monospace());
                        }
                    });
                    row.col(|ui| {
                        paint(ui);
                        if let Some(err) = &check.error {
                            ui.label(RichText::new(format!("⚠ {err}")).color(RED))
                                .on_hover_text(err);
                        } else if check.changed {
                            ui.label(
                                RichText::new(format!(
                                    "{} → {}",
                                    r.value.as_deref().unwrap_or_default(),
                                    check.new.as_deref().unwrap_or_default()
                                ))
                                .color(AMBER),
                            );
                        } else if !inside {
                            ui.label(RichText::new("outside WHERE").small().weak())
                                .on_hover_text(
                                    "Doesn't match the WHERE filter; the helpers skip it",
                                );
                        }
                    });
                });
            });
        if edited {
            e.edited();
        }
        range_action
    }

    // ---- UI: impact panel ---------------------------------------------------------------

    fn impact_ui(&mut self, ui: &mut Ui) {
        let strategy = self.strategy();
        let resync = self.resync;
        let Some(e) = &self.editor else { return };
        let t = &e.target;
        ScrollArea::vertical()
            .id_salt(("remap-impact", self.id))
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                ui.heading("Impact");
                ui.label(
                    RichText::new("Every column that is updated, with its affected rows.")
                        .small()
                        .weak(),
                );
                ui.add_space(4.0);
                for (c, col) in t.columns.iter().enumerate() {
                    egui::Frame::new()
                        .stroke(egui::Stroke::new(
                            1.0,
                            ui.visuals().widgets.noninteractive.bg_stroke.color,
                        ))
                        .corner_radius(egui::CornerRadius::same(4))
                        .inner_margin(Margin::symmetric(6, 4))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(col.display()).monospace().strong());
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let n = e.affected(c);
                                    ui.label(
                                        RichText::new(format!("{n} row(s)"))
                                            .monospace()
                                            .color(if n > 0 { BLUE } else { GREY }),
                                    );
                                });
                            });
                            ui.horizontal_wrapped(|ui| {
                                column_badges(ui, t, c);
                            });
                            let via: Vec<String> = t
                                .fks_into(c)
                                .map(|f| {
                                    format!(
                                        "{}: ({}) -> ({})",
                                        f.name,
                                        f.child_columns.join(", "),
                                        f.parent_columns.join(", ")
                                    )
                                })
                                .collect();
                            if !via.is_empty() {
                                ui.label(RichText::new(via.join("\n")).small().weak());
                            }
                        });
                }
                ui.add_space(8.0);
                ui.heading("Safety");
                for w in editor_warnings(t, &e.validation, strategy, resync) {
                    warning_row(ui, &w);
                }
            });
    }

    // ---- UI: drawer -------------------------------------------------------------------------

    fn drawer_ui(&mut self, ui: &mut Ui, app: &mut AppContext) {
        self.ensure_script(app);
        let blocked = self.run_blocker(app);
        let integer = self
            .editor
            .as_ref()
            .is_some_and(|e| e.target.target().kind.is_integer());
        let has_sequence = self
            .editor
            .as_ref()
            .is_some_and(|e| e.target.sequence.is_some());
        let mut action = None;
        ui.horizontal_wrapped(|ui| {
            for (d, label) in [
                (Drawer::Script, "SQL script"),
                (Drawer::DryRun, "▶ Dry run"),
                (Drawer::Result, "Remap result"),
            ] {
                ui.selectable_value(&mut self.drawer, d, label);
            }
            ui.separator();
            if integer {
                let auto = self.editor.as_ref().map_or(TmpStrategy::BelowMin, |e| {
                    TmpStrategy::default_for(&e.target)
                });
                ui.label("Temporary values");
                egui::ComboBox::from_id_salt(("remap-tmp", self.id))
                    .selected_text(self.strategy().label())
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.strategy,
                            None,
                            format!("automatic ({})", auto.label()),
                        );
                        for s in [TmpStrategy::BelowMin, TmpStrategy::AboveMax] {
                            ui.selectable_value(&mut self.strategy, Some(s), s.label());
                        }
                    })
                    .response
                    .on_hover_text(
                        "Values used between the two update phases. Below the minimum is the \
                         default; above the maximum suits CHECK (id > 0) constraints.",
                    );
            }
            if has_sequence && integer {
                ui.checkbox(&mut self.resync, "Resync sequence")
                    .on_hover_text("setval() the column's sequence to the new maximum");
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let can = blocked.is_none();
                let why = blocked.clone().unwrap_or_default();
                if ui
                    .add_enabled(
                        can,
                        egui::Button::new(RichText::new("⚠ Execute Remap…").color(Color32::WHITE))
                            .fill(DANGER),
                    )
                    .on_disabled_hover_text(&why)
                    .clicked()
                {
                    action = Some(DrawerAction::Confirm);
                }
                if ui
                    .add_enabled(can, egui::Button::new("▶ Dry Run"))
                    .on_hover_text("Run the whole script and roll it back")
                    .on_disabled_hover_text(&why)
                    .clicked()
                {
                    action = Some(DrawerAction::DryRun);
                }
                let have = self.script().is_some();
                if ui
                    .add_enabled(have, egui::Button::new("💾 Save .sql…"))
                    .clicked()
                {
                    action = Some(DrawerAction::Save);
                }
                if ui
                    .add_enabled(have, egui::Button::new("📋 Copy SQL"))
                    .clicked()
                {
                    action = Some(DrawerAction::Copy);
                }
            });
        });
        ui.separator();
        match self.drawer {
            Drawer::Script => self.script_view(ui),
            Drawer::DryRun => self.dry_run_view(ui),
            Drawer::Result => self.result_view(ui),
        }
        match action {
            Some(DrawerAction::Confirm) => self.confirm = Some(false),
            Some(DrawerAction::DryRun) => self.dry_run(app),
            Some(DrawerAction::Copy) => {
                if let (Some(s), Some(ctx)) = (self.script(), &self.ctx) {
                    app.copy_text(ctx, s.view.text().to_owned());
                    app.toasts.info("Remap script copied");
                }
            }
            Some(DrawerAction::Save) => {
                if let (Some(s), Some(ctx), Some(e)) = (self.script(), &self.ctx, &self.editor) {
                    let t = e.target.target();
                    app.save_file(
                        ctx,
                        SaveFile {
                            title: "Save key remap script",
                            file_name: format!("{}_{}_{}_remap.sql", t.schema, t.table, t.column)
                                .chars()
                                .map(|c| {
                                    if c.is_alphanumeric() || c == '_' || c == '.' {
                                        c
                                    } else {
                                        '_'
                                    }
                                })
                                .collect(),
                            filter_name: "SQL",
                            extensions: &["sql"],
                            contents: s.view.text().to_owned(),
                        },
                    );
                }
            }
            None => {}
        }
    }

    fn script_view(&mut self, ui: &mut Ui) {
        let id = Id::unique(("remap-sql", self.id));
        let Some(e) = &mut self.editor else { return };
        match e.built.as_mut().map(|b| &mut b.result) {
            Some(Ok(s)) => s.view.show(ui, id),
            Some(Err(why)) => {
                ui.label(RichText::new(why.as_str()).weak());
            }
            None => {}
        }
    }

    fn dry_run_view(&self, ui: &mut Ui) {
        if let Some(p) = self
            .pending
            .iter()
            .find(|p| matches!(p.job, Job::DryRun { .. }))
        {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(format!(
                    "Dry run in progress (rolled back at the end)… {}",
                    fmt_duration(p.started.elapsed())
                ));
            });
        }
        let Some(e) = &self.editor else { return };
        match &e.dry_run {
            None => {
                ui.label(
                    RichText::new(
                        "A dry run executes the whole script (locks, drops, updates, recreated \
                         foreign keys, sequence) in a transaction that is always rolled back, \
                         and compares each UPDATE's row count with the preview. No data is \
                         changed.",
                    )
                    .weak(),
                );
            }
            Some((version, r)) => {
                if *version != e.version {
                    ui.label(
                        RichText::new("The mapping changed since this dry run: run it again.")
                            .color(AMBER),
                    );
                }
                let script = self
                    .script()
                    .filter(|_| *version == e.version)
                    .map(|s| (s.script.as_ref(), s.entries.as_slice()));
                outcome_view(
                    ui,
                    Id::unique(("remap-dry", self.id)),
                    r,
                    &e.target,
                    script,
                    false,
                );
            }
        }
    }

    fn result_view(&self, ui: &mut Ui) {
        if self.has_pending(|j| matches!(j, Job::Execute { .. })) {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Remapping…");
            });
            return;
        }
        match &self.executed {
            None => {
                ui.label(RichText::new("No remap has run in this tab yet.").weak());
            }
            Some(x) => {
                ui.label(RichText::new(&x.summary).small().weak());
                outcome_view(
                    ui,
                    Id::unique(("remap-exec", self.id)),
                    &x.result,
                    // Expected counts belong to the state before the reload.
                    &RemapTarget::default(),
                    Some((x.script.as_ref(), &[])),
                    true,
                );
            }
        }
    }

    // ---- dialogs ---------------------------------------------------------------------------

    fn confirm_dialog(&mut self, ctx: &egui::Context, app: &mut AppContext) {
        let blocked = self.run_blocker(app);
        let (Some(mut acknowledged), Some(e), Some(s)) =
            (self.confirm, self.editor.as_ref(), self.script())
        else {
            self.confirm = None;
            return;
        };
        let t = &e.target;
        let mut execute = false;
        let mut cancel = false;
        let db = database_label(app);
        let dry_ok = e
            .dry_run
            .as_ref()
            .is_some_and(|(v, r)| *v == e.version && r.error.is_none());
        let response = egui::Modal::new(Id::unique(("remap-confirm", self.id))).show(ctx, |ui| {
            ui.set_width(560.0);
            ui.heading(RichText::new("⚠ Remap key values?").color(RED));
            ui.add_space(6.0);
            ui.label(summary(e, s.script.resyncs_sequence));
            if !db.is_empty() {
                ui.label(RichText::new(format!("Database: {db}")).small().weak());
            }
            ui.add_space(4.0);
            ScrollArea::vertical()
                .max_height(160.0)
                .id_salt("remap-confirm-cols")
                .show(ui, |ui| {
                    egui::Grid::new("remap-confirm-grid")
                        .striped(true)
                        .num_columns(2)
                        .show(ui, |ui| {
                            for (c, col) in t.columns.iter().enumerate() {
                                let n = e.affected(c);
                                if n == 0 {
                                    continue;
                                }
                                ui.label(RichText::new(col.display()).monospace());
                                ui.label(
                                    RichText::new(format!("{n} row(s)")).monospace().color(BLUE),
                                );
                                ui.end_row();
                            }
                        });
                });
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "The tables are locked (ACCESS EXCLUSIVE) until the transaction ends. \
                     References outside foreign keys (application ids, other systems) are \
                     not updated.",
                )
                .small(),
            );
            if !dry_ok {
                ui.label(RichText::new("No successful dry run for this mapping yet.").color(AMBER));
            }
            if let Some(why) = &blocked {
                ui.label(RichText::new(format!("Cannot execute: {why}")).color(RED));
            }
            ui.add_space(4.0);
            ui.checkbox(
                &mut acknowledged,
                "I have reviewed the mapping and backed up important data.",
            );
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add_enabled(
                            blocked.is_none() && acknowledged,
                            egui::Button::new(
                                RichText::new("Remap Keys").color(Color32::WHITE).strong(),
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
        } else {
            self.confirm = Some(acknowledged);
        }
    }

    fn switch_dialog(&mut self, ctx: &egui::Context, app: &mut AppContext) {
        let Some(sw) = &self.switch else { return };
        let changed = self.editor.as_ref().map_or(0, |e| e.validation.changed);
        let target = match &sw.column {
            Some(c) => format!("{}.{} ({c})", sw.table.schema, sw.table.name),
            None => format!("{}.{}", sw.table.schema, sw.table.name),
        };
        let mut decision = None;
        let response = egui::Modal::new(Id::unique(("remap-switch", self.id))).show(ctx, |ui| {
            ui.set_width(400.0);
            ui.heading("Discard your edits?");
            ui.label(format!(
                "{changed} new value(s) are not applied. Loading {target} discards them."
            ));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Keep editing").clicked() {
                    decision = Some(false);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .button(RichText::new("Discard and load").color(RED))
                        .clicked()
                    {
                        decision = Some(true);
                    }
                });
            });
        });
        if response.should_close() && decision.is_none() {
            decision = Some(false);
        }
        match decision {
            Some(true) => {
                if let Some(sw) = self.switch.take() {
                    self.set_table(sw.table, sw.column, app);
                }
            }
            Some(false) => self.switch = None,
            None => {}
        }
    }

    /// Scripted UI actions for screenshots (debug builds).
    #[cfg(debug_assertions)]
    pub fn dev_action(&mut self, action: &str, app: &mut AppContext) {
        if let Some(c) = action.strip_prefix("col=")
            && let Some(t) = self.table.clone()
        {
            self.set_table(t, Some(c.to_owned()), app);
            return;
        }
        if let Some(v) = action.strip_prefix("shift=") {
            self.offset = v.parse().unwrap_or(-1);
            let (opts, range) = (self.view_options(), self.range);
            if let Some(e) = &mut self.editor {
                let targets = e.targets(&opts, range);
                generator::shift(&mut e.inputs, &targets, self.offset);
                e.edited();
            }
            return;
        }
        // `where=COND` (no commas: they separate the actions).
        if let Some(c) = action.strip_prefix("where=") {
            self.where_text = c.to_owned();
            self.apply_where(app);
            return;
        }
        // `range=FROM:TO`, `range=FROM:` (to the end) or `range=` (all rows).
        if let Some(v) = action.strip_prefix("range=") {
            let shown = match (self.view_options(), &mut self.editor) {
                (o, Some(e)) => e.view(&o).len(),
                _ => 0,
            };
            self.range = v.split_once(':').and_then(|(a, b)| {
                let a = a.parse().ok()?;
                Some((a, b.parse().unwrap_or(shown)))
            });
            return;
        }
        if let Some(v) = action.strip_prefix("set=")
            && let Some((row, value)) = v.split_once(':')
            && let Some(e) = &mut self.editor
            && let Some(input) = row.parse::<usize>().ok().and_then(|r| e.inputs.get_mut(r))
        {
            *input = value.to_owned();
            e.edited();
            return;
        }
        match action {
            "renumber" => {
                let (opts, range) = (self.view_options(), self.range);
                if let Some(e) = &mut self.editor {
                    let targets = e.targets(&opts, range);
                    if let Ok(values) = generator::renumber(
                        &e.spec,
                        &e.target.rows,
                        &targets,
                        self.start,
                        self.step,
                    ) {
                        for (i, v) in values {
                            e.inputs[i] = v;
                        }
                        e.edited();
                    }
                }
            }
            "changed" => self.changed_only = !self.changed_only,
            "outside" => self.show_outside = !self.show_outside,
            "script" => self.drawer = Drawer::Script,
            "dryrun" => {
                self.ensure_script(app);
                self.dry_run(app);
            }
            "confirm" => {
                self.ensure_script(app);
                self.confirm = Some(true);
            }
            // Skips the confirmation: scratch databases only.
            "execute" => {
                self.ensure_script(app);
                self.execute(app);
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy)]
enum DrawerAction {
    Confirm,
    DryRun,
    Copy,
    Save,
}

/// `database on host:port as user`.
fn database_label(app: &AppContext) -> String {
    app.server
        .as_ref()
        .map(|i| format!("{} on {} as {}", i.database, app.endpoint, i.user))
        .unwrap_or_default()
}

/// One-paragraph summary for the confirmation and the result.
fn summary(e: &Editor, resync: bool) -> String {
    let t = &e.target;
    let seq = match (&t.sequence, resync) {
        (Some(s), true) => format!("Sequence {s} is resynced to the new maximum."),
        (Some(s), false) => format!("Sequence {s} is not changed."),
        (None, _) => "No sequence to resync.".into(),
    };
    format!(
        "{} key value(s) of {} change. {} referencing row(s) in {} table(s) are updated, \
         {} foreign key(s) are dropped and recreated. {seq} Everything runs in one \
         transaction.",
        e.validation.changed,
        t.target().display(),
        e.child_rows(),
        e.child_tables(),
        t.fks.len()
    )
}

fn column_badges(ui: &mut Ui, t: &RemapTarget, c: usize) {
    let col = &t.columns[c];
    if col.is_target() {
        chip(ui, "TARGET", PURPLE);
    } else {
        if col.oid == t.oid {
            chip(ui, "SELF-REF", PURPLE)
                .on_hover_text("A column of the target table referencing its own key");
        }
        if !col.unique.is_empty() {
            chip(ui, "CHILD UNIQUE", AMBER).on_hover_text(format!(
                "Part of {}: updated in two phases (old -> temporary -> new)",
                col.unique.join(", ")
            ));
        }
        if col.depth > 1 {
            chip(ui, "INDIRECT", GREY)
                .on_hover_text("References a referencing column (a key of a key)");
        }
        for f in t.fks_into(c) {
            if let Some(b) = generator::on_update_badge(f.on_update) {
                chip(ui, b, BLUE).on_hover_text(format!(
                    "{}: dropped for the remap, so the action does not run; the script \
                     updates the rows itself",
                    f.name
                ));
            }
        }
    }
    if !col.update_triggers.is_empty() {
        chip(ui, "TRIGGERS", AMBER).on_hover_text(format!(
            "UPDATE triggers: {}",
            col.update_triggers.join(", ")
        ));
    }
    if col.identity == Identity::Always {
        chip(ui, "IDENTITY ALWAYS", BLUE)
            .on_hover_text("Switched to BY DEFAULT for the update, then restored");
    }
    if !col.checks.is_empty() {
        chip(ui, "CHECK", AMBER).on_hover_text(col.checks.join(", "));
    }
    let delete_actions: Vec<&str> = t
        .fks_into(c)
        .filter(|f| f.on_delete != RefAction::NoAction)
        .map(|f| f.on_delete.sql())
        .collect();
    if !delete_actions.is_empty() {
        ui.label(
            RichText::new(format!("ON DELETE {}", delete_actions.join(", ")))
                .small()
                .weak(),
        );
    }
}

/// Statement-by-statement result: rows changed, expected rows (from the
/// preview, when `script` belongs to the current mapping), status.
fn outcome_view(
    ui: &mut Ui,
    id: Id,
    r: &DryRunResult,
    target: &RemapTarget,
    script: Option<(&RemapScript, &[RemapEntry])>,
    real: bool,
) {
    if let Some(err) = &r.error {
        error_frame(
            ui,
            if real {
                "Remap failed: rolled back, nothing changed"
            } else {
                "Dry run failed"
            },
            err,
        );
    } else if real && r.committed {
        ui.label(
            RichText::new(format!("✔ Remap committed in {}.", fmt_duration(r.elapsed)))
                .color(GREEN)
                .strong(),
        );
    } else if !real {
        ui.label(
            RichText::new(format!(
                "✔ Dry run succeeded in {} and was rolled back: the remap would work.",
                fmt_duration(r.elapsed)
            ))
            .color(GREEN),
        );
    }
    let expected = |i: usize| -> Option<u64> {
        let (s, entries) = script?;
        if entries.is_empty() {
            return None;
        }
        match s.statements.get(i)?.kind {
            StatementKind::Update { column, .. } => {
                Some(generator::expected_rows(target, entries, column))
            }
            _ => None,
        }
    };
    let is_update = |i: usize| {
        script.is_some_and(|(s, _)| {
            s.statements
                .get(i)
                .is_some_and(|st| matches!(st.kind, StatementKind::Update { phase, .. } if phase != Phase::ToTemp))
        })
    };
    ScrollArea::vertical()
        .id_salt(id)
        .auto_shrink([false; 2])
        .show(ui, |ui| {
            egui::Grid::new(id.with("grid"))
                .striped(true)
                .num_columns(4)
                .show(ui, |ui| {
                    ui.strong("Statement");
                    ui.strong("Rows");
                    ui.strong("Preview");
                    ui.strong("Status");
                    ui.end_row();
                    for s in &r.statements {
                        let i = s.step.unwrap_or(usize::MAX);
                        let label = RichText::new(&s.label);
                        ui.label(if is_update(i) {
                            label.strong()
                        } else {
                            label.weak()
                        });
                        ui.label(RichText::new(s.rows.to_string()).monospace());
                        match expected(i) {
                            Some(n) => {
                                ui.label(RichText::new(n.to_string()).monospace());
                                if n == s.rows {
                                    ui.label(RichText::new("✔ match").color(GREEN));
                                } else {
                                    ui.label(
                                        RichText::new("differs (data changed since loading?)")
                                            .color(AMBER),
                                    );
                                }
                            }
                            None => {
                                ui.label("");
                                ui.label(RichText::new("ok").weak());
                            }
                        }
                        ui.end_row();
                    }
                });
        });
}

/// The safety warnings, with a blocker first when rows are invalid.
fn editor_warnings(
    target: &RemapTarget,
    validation: &Validation,
    strategy: TmpStrategy,
    resync: bool,
) -> Vec<SafetyWarning> {
    let mut w = generator::warnings(target, validation.changed, strategy, resync);
    if validation.errors > 0 {
        w.insert(
            0,
            SafetyWarning::new(
                Severity::Blocker,
                format!("{} invalid new value(s)", validation.errors),
                "Fix the rows marked in red.",
            ),
        );
    }
    w
}

impl ToolTab for KeyRemapTab {
    fn id(&self) -> TabId {
        self.id
    }

    fn title(&self) -> String {
        match (&self.table, &self.column) {
            (Some(t), Some(c)) => format!("Remap: {}.{c}", t.name),
            (Some(t), None) => format!("Remap: {}", t.name),
            _ => ToolKind::KeyRemap.title().to_owned(),
        }
    }

    fn icon(&self) -> &'static str {
        ToolKind::KeyRemap.icon()
    }

    fn badge(&self) -> TabBadge {
        TabBadge::Tool
    }

    fn tool_kind(&self) -> Option<ToolKind> {
        Some(ToolKind::KeyRemap)
    }

    fn tooltip(&self) -> String {
        match &self.table {
            Some(t) => format!(
                "{}\n{}.{}{}",
                ToolKind::KeyRemap.title(),
                t.schema,
                t.name,
                self.column
                    .as_ref()
                    .map(|c| format!(" ({c})"))
                    .unwrap_or_default()
            ),
            None => ToolKind::KeyRemap.description().to_owned(),
        }
    }

    fn busy(&self) -> bool {
        !self.pending.is_empty()
    }

    fn dirty(&self) -> bool {
        self.dirty_edits()
    }

    fn holds_session(&self) -> bool {
        self.has_pending(|j| matches!(j, Job::Execute { .. }))
    }

    fn picks_table(&self) -> bool {
        true
    }

    fn current_table(&self) -> Option<&TableSummary> {
        self.table.as_ref()
    }

    fn table_locked(&self) -> Option<&'static str> {
        self.running_script()
            .then_some("A dry run or remap is running; the table can change once it finishes.")
    }

    fn pick_table(&mut self, table: TableSummary, app: &mut AppContext) {
        if self.table.as_ref() != Some(&table) {
            self.request_switch(table, None, app);
        }
    }

    fn ui(&mut self, ui: &mut Ui, app: &mut AppContext) {
        self.ctx = Some(ui.ctx().clone());
        egui::Panel::top(("remap-top", self.id))
            .frame(egui::Frame::NONE.inner_margin(Margin {
                left: 0,
                right: 8,
                top: 0,
                bottom: 6,
            }))
            .show(ui, |ui| self.setup_bar(ui, app));
        if self.editor.is_some() {
            egui::Panel::bottom(("remap-drawer", self.id))
                .resizable(true)
                .default_size(300.0)
                .size_range(120.0..=900.0)
                .frame(egui::Frame::NONE.inner_margin(Margin {
                    left: 0,
                    right: 8,
                    top: 6,
                    bottom: 4,
                }))
                .show(ui, |ui| self.drawer_ui(ui, app));
            egui::Panel::right(("remap-impact", self.id))
                .resizable(true)
                .default_size(400.0)
                .size_range(260.0..=900.0)
                .show(ui, |ui| self.impact_ui(ui));
        }
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.inner_margin(Margin {
                left: 0,
                right: 8,
                top: 4,
                bottom: 0,
            }))
            .show(ui, |ui| {
                if let Some(err) = &self.error {
                    error_frame(ui, "Cannot remap this table", err);
                }
                if self.editor.is_some() {
                    self.toolbar(ui);
                    ui.add_space(4.0);
                    self.mapping_table(ui);
                } else if self.error.is_none() {
                    intro(ui, self.table.is_some(), app.connected().is_some());
                }
            });
    }

    fn modals(&mut self, ctx: &egui::Context, app: &mut AppContext) {
        if self.confirm.is_some() {
            self.confirm_dialog(ctx, app);
        }
        if self.switch.is_some() {
            self.switch_dialog(ctx, app);
        }
    }

    fn on_db_event(&mut self, event: &mut Option<DbEvent>, app: &mut AppContext) {
        let Some(DbEvent::RemapFinished { tab, request, .. }) = event else {
            return;
        };
        if *tab != self.id {
            return;
        }
        let request = *request;
        let Some(DbEvent::RemapFinished { result, .. }) = event.take() else {
            return;
        };
        let Some(pos) = self.pending.iter().position(|p| p.request == request) else {
            return;
        };
        let pending = self.pending.remove(pos);
        self.finish(pending, result.map(|b| *b), app);
    }

    fn on_connection(&mut self, change: ConnectionChange, app: &mut AppContext) {
        match change {
            ConnectionChange::Connected => {
                if self.editor.is_none() && self.table.is_some() {
                    self.load(app);
                }
            }
            ConnectionChange::Disconnected => {
                let executing = self.holds_session();
                self.pending.clear();
                self.where_requested = None;
                if executing && let Some(x) = &mut self.executed {
                    x.result.error = Some(
                        "The connection closed while the remap was running. Unless COMMIT had \
                         completed, PostgreSQL rolled the transaction back. Reload to see the \
                         current values."
                            .into(),
                    );
                    self.drawer = Drawer::Result;
                }
            }
            ConnectionChange::TargetChanged => {
                self.pending.clear();
                self.table = None;
                self.column = None;
                self.candidates.clear();
                self.editor = None;
                self.error = None;
                self.executed = None;
                self.confirm = None;
                self.switch = None;
                self.where_text.clear();
                self.where_applied = None;
                self.where_requested = None;
                self.where_error = None;
                self.show_outside = false;
                self.range = None;
            }
        }
    }

    fn on_close(&mut self, app: &mut AppContext) {
        for p in &self.pending {
            app.db.cancel_query(p.request);
        }
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

fn intro(ui: &mut Ui, has_table: bool, connected: bool) {
    ui.add_space(24.0);
    ui.vertical_centered(|ui| {
        ui.label(
            RichText::new(format!(
                "{} {}",
                ToolKind::KeyRemap.icon(),
                ToolKind::KeyRemap.title()
            ))
            .size(20.0)
            .strong(),
        );
        ui.add_space(8.0);
        if !connected {
            ui.label(RichText::new("Connect to a database first.").weak());
        } else if !has_table {
            ui.label(RichText::new("Click a table in the Tables sidebar to start.").weak());
        }
        ui.add_space(8.0);
        for line in [
            "1. Pick a table: its primary key (or a UNIQUE column) is loaded with every column that references it.",
            "2. Type new values, or Renumber / Shift them; duplicates and bad values are flagged as you type.",
            "3. Review the impact and warnings, dry run, then execute: one transaction, collision-safe.",
        ] {
            ui.label(RichText::new(line).weak());
        }
        ui.add_space(8.0);
        ui.label(
            RichText::new(
                "Foreign keys are dropped and recreated from their exact definitions; values \
                 referenced outside foreign keys are not updated.",
            )
            .small()
            .weak(),
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::remap::{ParentRow, RemapColumn, ValueKind};

    fn target() -> RemapTarget {
        target_with(&["3", "4"])
    }

    fn target_with(values: &[&str]) -> RemapTarget {
        let col = |table: &str, name: &str, oid: u32, depth: usize| RemapColumn {
            oid,
            schema: "s".into(),
            table: table.into(),
            column: name.into(),
            type_sql: "integer".into(),
            base_type_sql: "integer".into(),
            kind: ValueKind::Int4,
            max_len: None,
            identity: Identity::None,
            not_null: true,
            unique: Vec::new(),
            checks: Vec::new(),
            update_triggers: Vec::new(),
            row_security: false,
            depth,
        };
        let mut refs = vec![std::collections::HashMap::new(); 2];
        refs[1].insert("3".to_owned(), 7);
        RemapTarget {
            oid: 1,
            schema: "s".into(),
            table: "t".into(),
            columns: vec![col("t", "id", 1, 0), col("c", "t_id", 2, 1)],
            rows: values
                .iter()
                .map(|v| ParentRow {
                    value: Some((*v).into()),
                    context: Vec::new(),
                })
                .collect(),
            refs,
            ..Default::default()
        }
    }

    #[test]
    fn editor_counts_follow_the_edits() {
        let mut e = Editor::new(target());
        assert_eq!(e.validation.changed, 0);
        e.inputs[0] = "1".into();
        e.edited();
        assert_eq!(e.affected(0), 1);
        assert_eq!(e.affected(1), 7);
        assert_eq!(e.child_tables(), 1);
        e.inputs[1] = "1".into();
        e.edited();
        let w = editor_warnings(&e.target, &e.validation, TmpStrategy::BelowMin, true);
        assert_eq!(w[0].severity, Severity::Blocker);
    }

    #[test]
    fn helpers_target_the_shown_rows_inside_the_filter() {
        let mut e = Editor::new(target_with(&["1", "2", "3", "4", "5", "6"]));
        let opts = |outside: bool, filter: &str| ViewOptions {
            filter: filter.into(),
            changed_only: false,
            outside,
        };
        assert_eq!(e.targets(&opts(false, ""), None), [0, 1, 2, 3, 4, 5]);
        // Rows #4.. of the list: open a gap at 4.
        let gap = e.targets(&opts(false, ""), Some((4, 6)));
        assert_eq!(gap, [3, 4, 5]);
        generator::shift(&mut e.inputs, &gap, 1);
        e.edited();
        assert!(e.validation.ok());
        assert_eq!(e.inputs, ["1", "2", "3", "5", "6", "7"]);

        // WHERE id >= 4 matches the last three rows.
        e.set_scope(Some(vec!["4".into(), "5".into(), "6".into()]));
        assert_eq!(e.scoped_rows(), 3);
        assert_eq!(e.view(&opts(false, "")), [3, 4, 5]);
        // Positions count in the list shown: #2..#3 are rows 5 and 6.
        assert_eq!(e.targets(&opts(false, ""), Some((2, 3))), [4, 5]);
        // Listing the rows outside the filter never makes them targets.
        assert_eq!(e.view(&opts(true, "")).len(), 6);
        assert_eq!(e.targets(&opts(true, ""), Some((1, 6))), [3, 4, 5]);
        assert_eq!(
            e.targets(&opts(true, ""), Some((1, 2))),
            Vec::<usize>::new()
        );
        // The text filter narrows further (it also matches new values).
        assert_eq!(e.targets(&opts(false, "6"), None), [4, 5]);
        // A range past the end is clamped.
        assert_eq!(e.targets(&opts(false, ""), Some((3, 99))), [5]);
        e.set_scope(None);
        assert_eq!(e.view(&opts(false, "")).len(), 6);
    }

    #[test]
    fn dirty_tracks_unapplied_edits() {
        let mut tab = KeyRemapTab::new(1);
        assert!(!tab.dirty());
        tab.editor = Some(Editor::new(target()));
        assert!(!tab.dirty());
        if let Some(e) = &mut tab.editor {
            e.inputs[1] = "9".into();
            e.edited();
        }
        assert!(tab.dirty());
        assert_eq!(tab.title(), "Key / Value Remapper");
    }
}
