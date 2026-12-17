//! Query dashboard: a saved (or new) parameterized query with an input form,
//! a non-blocking runner and a presentable result grid.
//!
//! Each tab is independent: its own draft SQL, parameter values, results,
//! loading and error state. Several dashboards can run at the same time;
//! each run uses its own pooled database session.

use std::any::Any;
use std::collections::BTreeMap;
use std::time::Instant;

use egui::text::LayoutJob;
use egui::{
    Align, Color32, CornerRadius, FontId, Frame, Key, Layout, Margin, Modifiers, RichText,
    ScrollArea, Stroke, TextEdit, Ui,
};

use super::{
    AMBER, AppContext, ConnectionChange, GREEN, RED, SaveFile, ShellRequest, TabBadge, TabId,
    ToolTab, chip, error_frame,
};
use crate::db::{DbCommand, DbEvent};
use crate::query::executor::{DEFAULT_MAX_ROWS, MAX_ROWS_LIMIT};
use crate::query::{CompiledQuery, ParamType, QueryRequest, TemplateError, compile, export};
use crate::storage::queries::{QueryStoreChange, SavedQuery};
use crate::ui::highlight::highlight_sql;
use crate::ui::tabs::column_reorder::fmt_duration;
use crate::ui::widgets::data_table::DataTable;

/// Where and how the current results were produced.
struct RunInfo {
    database: String,
}

pub struct QueryDashboardTab {
    id: TabId,
    /// Name in the query store this tab is linked to; `None` = unsaved.
    saved_name: Option<String>,
    /// Last saved / loaded state, to detect unsaved changes.
    baseline: SavedQuery,
    draft: SavedQuery,
    compiled: Result<CompiledQuery, TemplateError>,
    /// SQL `compiled` was built from.
    compiled_from: Option<String>,
    /// Raw input text per placeholder name.
    inputs: BTreeMap<String, String>,
    show_editor: bool,
    max_rows: usize,
    running: Option<u64>,
    run_started: Option<Instant>,
    error: Option<String>,
    grid: Option<DataTable>,
    run_info: Option<RunInfo>,
    save_error: Option<String>,
    /// Highlighted editor text, keyed by (text hash, dark mode, wrap width).
    editor_job: Option<(u64, LayoutJob)>,
}

impl QueryDashboardTab {
    /// A dashboard for a saved query.
    pub fn from_saved(id: TabId, query: SavedQuery) -> Self {
        let mut tab = Self::new(id, query.clone());
        tab.saved_name = Some(query.name.clone());
        tab
    }

    /// An unsaved query (from "New query"); opens with the editor shown.
    pub fn new_draft(id: TabId, name: String, sql: String) -> Self {
        let mut query = SavedQuery::new(name, sql);
        query.read_only = true;
        let mut tab = Self::new(id, query);
        tab.show_editor = true;
        tab
    }

    fn new(id: TabId, query: SavedQuery) -> Self {
        let mut tab = Self {
            id,
            saved_name: None,
            baseline: query.clone(),
            draft: query,
            compiled: Ok(CompiledQuery {
                sql: String::new(),
                params: Vec::new(),
            }),
            compiled_from: None,
            inputs: BTreeMap::new(),
            show_editor: false,
            max_rows: DEFAULT_MAX_ROWS,
            running: None,
            run_started: None,
            error: None,
            grid: None,
            run_info: None,
            save_error: None,
            editor_job: None,
        };
        tab.recompile();
        tab
    }

    /// Name in the query store this tab shows, if saved.
    pub fn saved_name(&self) -> Option<&str> {
        self.saved_name.as_deref()
    }

    pub fn is_running(&self) -> bool {
        self.running.is_some()
    }

    /// Recompile when the SQL changed; keep inputs of surviving placeholders.
    fn recompile(&mut self) {
        if self.compiled_from.as_deref() == Some(self.draft.sql.as_str()) {
            return;
        }
        self.compiled = compile(&self.draft.sql);
        self.compiled_from = Some(self.draft.sql.clone());
        if let Ok(c) = &self.compiled {
            let mut inputs = BTreeMap::new();
            for p in &c.params {
                let value = self
                    .inputs
                    .get(&p.name)
                    .cloned()
                    .unwrap_or_else(|| p.initial_input());
                inputs.insert(p.name.clone(), value);
            }
            self.inputs = inputs;
        }
    }

    fn reset_defaults(&mut self) {
        if let Ok(c) = &self.compiled {
            self.inputs = c
                .params
                .iter()
                .map(|p| (p.name.clone(), p.initial_input()))
                .collect();
        }
    }

    /// Per-placeholder validation errors for the current inputs.
    fn input_errors(&self) -> BTreeMap<String, String> {
        match &self.compiled {
            Ok(c) => c
                .params
                .iter()
                .filter_map(|p| {
                    let input = self.inputs.get(&p.name).map_or("", String::as_str);
                    p.ty.parse_value(input).err().map(|e| (p.name.clone(), e))
                })
                .collect(),
            Err(_) => BTreeMap::new(),
        }
    }

    fn can_run(&self, app: &AppContext) -> bool {
        app.connected().is_some()
            && self.running.is_none()
            && self.compiled.is_ok()
            && !self.draft.sql.trim().is_empty()
            && self.input_errors().is_empty()
    }

    fn run(&mut self, app: &mut AppContext) {
        self.recompile();
        if !self.can_run(app) {
            return;
        }
        let Ok(compiled) = &self.compiled else { return };
        let values = match compiled.bind(&self.inputs) {
            Ok(v) => v,
            Err(errors) => {
                self.error = Some(
                    errors
                        .iter()
                        .map(|(n, e)| format!("{n}: {e}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
                return;
            }
        };
        let request = app.next_id();
        app.db.send(DbCommand::RunQuery(Box::new(QueryRequest {
            tab: self.id,
            request,
            sql: compiled.sql.clone(),
            types: compiled.params.iter().map(|p| p.ty).collect(),
            params: values,
            read_only: self.draft.read_only,
            max_rows: self.max_rows,
        })));
        self.running = Some(request);
        self.run_started = Some(Instant::now());
        self.error = None;
        self.run_info = Some(RunInfo {
            database: app
                .connected()
                .map(|s| format!("{}@{}", s.user, s.database))
                .unwrap_or_default(),
        });
        app.status = format!("Running \"{}\"…", self.title());
    }

    fn cancel(&mut self, app: &mut AppContext) {
        if let Some(request) = self.running {
            app.db.cancel_query(request);
            app.status = "Cancel requested".into();
        }
    }

    fn save(&mut self, app: &mut AppContext) {
        self.save_error = None;
        let mut query = self.draft.clone();
        query.name = query.name.trim().to_owned();
        query.folder = query.folder.trim().to_owned();
        if query.name.is_empty() {
            self.save_error = Some("Give the query a name first.".into());
            self.show_editor = true;
            return;
        }
        match app
            .queries
            .upsert(self.saved_name.as_deref(), query.clone())
        {
            Ok(change) => {
                app.toasts
                    .success(format!("Saved query \"{}\"", query.name));
                app.status = format!(
                    "Saved query \"{}\" in {}",
                    query.name,
                    app.queries.path().display()
                );
                self.saved_name = Some(query.name.clone());
                self.draft = query.clone();
                self.baseline = query;
                app.requests.push(ShellRequest::QueriesChanged(change));
            }
            Err(e) => self.save_error = Some(e.to_string()),
        }
    }

    fn save_as_new(&mut self, app: &mut AppContext) {
        let base = match self.draft.name.trim() {
            "" => "Untitled query",
            n => n,
        };
        self.draft.name = app.queries.free_name(base);
        self.saved_name = None;
        self.save(app);
    }

    fn revert(&mut self) {
        self.draft = self.baseline.clone();
        self.save_error = None;
        self.recompile();
    }

    // ---- sections --------------------------------------------------------------------

    fn header(&mut self, ui: &mut Ui, app: &mut AppContext) {
        let dirty = self.dirty();
        ui.horizontal(|ui| {
            ui.heading(self.title());
            if !self.draft.folder.trim().is_empty() {
                chip(
                    ui,
                    self.draft.folder.trim(),
                    Color32::from_rgb(0x90, 0x90, 0x90),
                );
            }
            if self.saved_name.is_none() {
                chip(ui, "unsaved", AMBER);
            } else if dirty {
                chip(ui, "modified", AMBER);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let can_save =
                    app.queries.load_error().is_none() && (dirty || self.saved_name.is_none());
                if ui
                    .add_enabled(can_save, egui::Button::new("💾 Save"))
                    .on_hover_text(format!("Save to {} (Ctrl+S)", app.queries.path().display()))
                    .on_disabled_hover_text(if app.queries.load_error().is_some() {
                        "The queries file has errors; fix it first."
                    } else {
                        "No unsaved changes"
                    })
                    .clicked()
                {
                    self.save(app);
                }
                ui.toggle_value(&mut self.show_editor, "✏ Edit SQL")
                    .on_hover_text("Show or hide the SQL editor and query details");
            });
        });
        if !self.draft.description.trim().is_empty() {
            ui.label(RichText::new(self.draft.description.trim()).weak());
        }
        if let Some(e) = &self.save_error {
            ui.label(RichText::new(format!("⛔ {e}")).color(RED));
        }
    }

    fn editor(&mut self, ui: &mut Ui, app: &mut AppContext) {
        Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label("Name");
                ui.add(
                    TextEdit::singleline(&mut self.draft.name)
                        .hint_text("Query name (required to save)")
                        .desired_width(260.0),
                );
                ui.add_space(8.0);
                ui.label("Folder");
                ui.add(
                    TextEdit::singleline(&mut self.draft.folder)
                        .hint_text("optional")
                        .desired_width(160.0),
                );
                let folders = app.queries.folders();
                if !folders.is_empty() {
                    ui.menu_button("▾", |ui| {
                        for f in folders {
                            if ui.button(&f).clicked() {
                                self.draft.folder = f;
                                ui.close();
                            }
                        }
                    })
                    .response
                    .on_hover_text("Pick an existing folder");
                }
            });
            ui.horizontal(|ui| {
                ui.label("Description");
                ui.add(
                    TextEdit::singleline(&mut self.draft.description)
                        .hint_text("optional")
                        .desired_width(f32::INFINITY),
                );
            });
            ui.add_space(4.0);
            let dark = ui.visuals().dark_mode;
            let editor_job = &mut self.editor_job;
            let mut layouter = |ui: &Ui, text: &dyn egui::TextBuffer, wrap_width: f32| {
                let key = {
                    use std::hash::{Hash, Hasher};
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    text.as_str().hash(&mut h);
                    dark.hash(&mut h);
                    wrap_width.to_bits().hash(&mut h);
                    h.finish()
                };
                if editor_job.as_ref().map(|(k, _)| *k) != Some(key) {
                    let mut job = highlight_sql(text.as_str(), FontId::monospace(13.0), dark);
                    job.wrap.max_width = wrap_width;
                    *editor_job = Some((key, job));
                }
                let job = editor_job.as_ref().map(|(_, j)| j.clone()).unwrap_or_default();
                ui.ctx().fonts_mut(|f| f.layout_job(job))
            };
            ScrollArea::vertical()
                .id_salt(("query-sql", self.id))
                .max_height(260.0)
                .show(ui, |ui| {
                    ui.add(
                        TextEdit::multiline(&mut self.draft.sql)
                            .code_editor()
                            .desired_rows(8)
                            .desired_width(f32::INFINITY)
                            .hint_text(
                                "SELECT * FROM orders\nWHERE status = {{status:text=ACTIVE}}\n  AND total >= {{min_total:numeric=100}}\nLIMIT {{limit_rows:int=50}}",
                            )
                            .layouter(&mut layouter),
                    );
                });

            ui.horizontal_wrapped(|ui| {
                match &self.compiled {
                    Ok(c) if c.params.is_empty() => {
                        ui.label(RichText::new("✔ No placeholders").color(GREEN).small());
                    }
                    Ok(c) => {
                        ui.label(
                            RichText::new(format!(
                                "✔ {} parameter{}: {}",
                                c.params.len(),
                                if c.params.len() == 1 { "" } else { "s" },
                                c.params
                                    .iter()
                                    .map(|p| format!("${} {}:{}", p.index, p.name, p.ty))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ))
                            .color(GREEN)
                            .small(),
                        );
                    }
                    Err(e) => {
                        ui.label(RichText::new(format!("✖ {e}")).color(RED).small());
                    }
                }
                ui.label(
                    RichText::new(
                        "· syntax: {{name}}, {{name:type}}, {{name:type=default}}, {{name:type=default|Label}} \
                         · types: text int numeric float bool date uuid",
                    )
                    .small()
                    .weak(),
                );
            });
            ui.horizontal(|ui| {
                let dirty = self.dirty();
                if ui
                    .add_enabled(self.saved_name.is_some() && dirty, egui::Button::new("↺ Revert"))
                    .on_hover_text("Discard unsaved changes")
                    .clicked()
                {
                    self.revert();
                }
                if ui
                    .add_enabled(
                        app.queries.load_error().is_none(),
                        egui::Button::new("Save as new…"),
                    )
                    .on_hover_text("Save a copy under a new name; this tab switches to the copy")
                    .clicked()
                {
                    self.save_as_new(app);
                }
            });
        });
    }

    fn parameters(&mut self, ui: &mut Ui) {
        let Ok(compiled) = &self.compiled else {
            return;
        };
        if compiled.params.is_empty() {
            return;
        }
        let errors = self.input_errors();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(10.0, 6.0);
            for p in &compiled.params {
                let value = self.inputs.entry(p.name.clone()).or_default();
                let error = errors.get(&p.name);
                Frame::group(ui.style())
                    .inner_margin(Margin::symmetric(8, 4))
                    .show(ui, |ui| {
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(p.label()).strong());
                                ui.label(RichText::new(p.ty.name()).small().weak())
                                    .on_hover_text(format!(
                                        "{{{{{}}}}} is sent as ${} ({}).{}",
                                        p.name,
                                        p.index,
                                        p.ty.pg_type(),
                                        if p.ty.empty_is_null() {
                                            " Leave empty for NULL."
                                        } else if p.ty == ParamType::Text {
                                            " Empty means '' (use NULLIF in SQL for NULL)."
                                        } else {
                                            ""
                                        }
                                    ));
                            });
                            if p.ty == ParamType::Bool {
                                let mut checked = value.trim().eq_ignore_ascii_case("true");
                                let text = if checked { "true" } else { "false" };
                                if ui.checkbox(&mut checked, text).changed() {
                                    *value = checked.to_string();
                                }
                            } else {
                                ui.horizontal(|ui| {
                                    ui.scope(|ui| {
                                        if error.is_some() {
                                            let stroke = Stroke::new(1.5, RED);
                                            let v = ui.visuals_mut();
                                            v.widgets.inactive.bg_stroke = stroke;
                                            v.widgets.hovered.bg_stroke = stroke;
                                            v.selection.stroke = stroke;
                                        }
                                        let width = match p.ty {
                                            ParamType::Uuid => 290.0,
                                            ParamType::Text => 180.0,
                                            _ => 120.0,
                                        };
                                        let hint = if p.ty.empty_is_null() {
                                            format!("{} · empty = NULL", p.ty.hint())
                                        } else {
                                            p.ty.hint().to_owned()
                                        };
                                        let mut edit = TextEdit::singleline(value)
                                            .hint_text(hint)
                                            .desired_width(width);
                                        if p.ty.is_numeric()
                                            || matches!(p.ty, ParamType::Date | ParamType::Uuid)
                                        {
                                            edit = edit.font(egui::TextStyle::Monospace);
                                        }
                                        ui.add(edit);
                                    });
                                    if !value.is_empty()
                                        && ui
                                            .small_button("✖")
                                            .on_hover_text(if p.ty.empty_is_null() {
                                                "Clear (NULL)"
                                            } else {
                                                "Clear"
                                            })
                                            .clicked()
                                    {
                                        value.clear();
                                    }
                                });
                                if let Some(e) = error {
                                    ui.label(RichText::new(e).small().color(RED));
                                }
                            }
                        });
                    });
            }
        });
    }

    fn run_bar(&mut self, ui: &mut Ui, app: &mut AppContext) {
        ui.horizontal_wrapped(|ui| {
            let can_run = self.can_run(app);
            if self.running.is_some() {
                ui.spinner();
                let secs = self.run_started.map_or(0.0, |t| t.elapsed().as_secs_f32());
                ui.label(format!("Running… {secs:.1}s"));
                if ui
                    .button("■ Cancel")
                    .on_hover_text("Ask the server to cancel this query")
                    .clicked()
                {
                    self.cancel(app);
                }
            } else {
                let run = ui
                    .add_enabled(
                        can_run,
                        egui::Button::new(RichText::new("▶ Run").strong().color(Color32::WHITE))
                            .fill(Color32::from_rgb(0x2a, 0x7a, 0x3a))
                            .min_size(egui::vec2(80.0, 0.0)),
                    )
                    .on_hover_text("Run the query (Ctrl+Enter)")
                    .on_disabled_hover_text(if app.connected().is_none() {
                        "Connect to a database first."
                    } else if self.compiled.is_err() {
                        "Fix the SQL template error first."
                    } else if self.draft.sql.trim().is_empty() {
                        "Write some SQL first (Edit SQL)."
                    } else {
                        "Fix the highlighted parameters first."
                    });
                if run.clicked() {
                    self.run(app);
                }
            }
            let has_params = self.compiled.as_ref().is_ok_and(|c| !c.params.is_empty());
            if ui
                .add_enabled(has_params, egui::Button::new("↺ Reset Defaults"))
                .on_hover_text("Restore every parameter to its default value")
                .clicked()
            {
                self.reset_defaults();
            }
            ui.separator();

            let (text, color, tip) = if self.draft.read_only {
                (
                    "🔒 Read-only",
                    GREEN,
                    "Runs inside BEGIN TRANSACTION READ ONLY: writes to tables are rejected by \
                     the server. Click to unlock write mode for this query.",
                )
            } else {
                (
                    "🔓 Write mode",
                    RED,
                    "Write mode: the query runs in a normal transaction and COMMITs. INSERT, \
                     UPDATE, DELETE and DDL take effect. Click to go back to read-only.",
                )
            };
            if ui
                .add(egui::Button::selectable(
                    !self.draft.read_only,
                    RichText::new(text).color(color).strong(),
                ))
                .on_hover_text(tip)
                .clicked()
            {
                self.draft.read_only = !self.draft.read_only;
                if !self.draft.read_only {
                    app.toasts
                        .error("Write mode unlocked: this query can change data");
                }
            }
            ui.separator();
            ui.label("Max rows");
            let mut max = self.max_rows;
            if ui
                .add(
                    egui::DragValue::new(&mut max)
                        .range(1..=MAX_ROWS_LIMIT)
                        .speed(100.0),
                )
                .on_hover_text("Rows fetched at most; the query stops on the server after that.")
                .changed()
            {
                self.max_rows = max;
            }
        });
    }

    fn footer(&mut self, ui: &mut Ui, app: &mut AppContext) {
        ui.horizontal_wrapped(|ui| {
            match &self.grid {
                Some(grid) => {
                    let out = &grid.output;
                    if out.columns.is_empty() {
                        ui.label(match out.rows_affected {
                            Some(n) => format!("Rows affected: {n}"),
                            None => "Statement executed".to_owned(),
                        });
                    } else {
                        ui.label(
                            RichText::new(format!("Rows returned: {}", out.rows.len())).strong(),
                        );
                        if out.truncated {
                            ui.label(
                                RichText::new(format!(
                                    "(stopped at the {} row limit)",
                                    out.rows.len()
                                ))
                                .color(AMBER),
                            );
                        }
                    }
                    ui.separator();
                    ui.label(format!("Execution time: {}", fmt_duration(out.elapsed)));
                    ui.separator();
                    if out.read_only {
                        ui.label(RichText::new("🔒 Read-only").color(GREEN));
                    } else {
                        ui.label(RichText::new("🔓 Read-write (committed)").color(RED));
                    }
                    if let Some(info) = &self.run_info
                        && !info.database.is_empty()
                    {
                        ui.separator();
                        ui.label(RichText::new(&info.database).weak());
                    }
                }
                None => {
                    let mode = if self.draft.read_only {
                        RichText::new("🔒 Read-only").color(GREEN)
                    } else {
                        RichText::new("🔓 Write mode").color(RED)
                    };
                    ui.label(RichText::new("No results yet.").weak());
                    ui.separator();
                    ui.label(mode);
                }
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let exportable = self
                    .grid
                    .as_ref()
                    .is_some_and(|g| !g.output.columns.is_empty());
                let ctx = ui.ctx().clone();
                let base_name = file_stem(&self.title());
                if ui
                    .add_enabled(exportable, egui::Button::new("Export JSON…"))
                    .on_hover_text("Save the displayed rows as a JSON array of objects")
                    .clicked()
                    && let Some(g) = &self.grid
                {
                    app.save_file(
                        &ctx,
                        SaveFile {
                            title: "Export JSON",
                            file_name: format!("{base_name}.json"),
                            filter_name: "JSON",
                            extensions: &["json"],
                            contents: export::to_json(&g.output.columns, g.visible_rows()),
                        },
                    );
                }
                if ui
                    .add_enabled(exportable, egui::Button::new("Export CSV…"))
                    .on_hover_text("Save the displayed rows as CSV")
                    .clicked()
                    && let Some(g) = &self.grid
                {
                    app.save_file(
                        &ctx,
                        SaveFile {
                            title: "Export CSV",
                            file_name: format!("{base_name}.csv"),
                            filter_name: "CSV",
                            extensions: &["csv"],
                            contents: export::to_csv(&g.output.columns, g.visible_rows()),
                        },
                    );
                }
                if ui
                    .add_enabled(exportable, egui::Button::new("📋 Copy CSV"))
                    .clicked()
                    && let Some(g) = &self.grid
                {
                    let csv = export::to_csv(&g.output.columns, g.visible_rows());
                    app.copy_text(&ctx, csv);
                    app.toasts
                        .success(format!("Copied {} rows as CSV", g.visible_count()));
                }
                if ui
                    .add_enabled(exportable, egui::Button::new("📋 Copy Markdown"))
                    .clicked()
                    && let Some(g) = &self.grid
                {
                    let md = export::to_markdown(&g.output.columns, g.visible_rows());
                    app.copy_text(&ctx, md);
                    app.toasts.success(format!(
                        "Copied {} rows as a Markdown table",
                        g.visible_count()
                    ));
                }
                if exportable {
                    ui.label(RichText::new("Exports the rows shown:").small().weak());
                }
            });
        });
    }

    fn results(&mut self, ui: &mut Ui, app: &mut AppContext) {
        if let Some(e) = &self.error {
            error_frame(ui, "Query failed", e);
            ui.add_space(6.0);
        }
        match &mut self.grid {
            Some(grid) if !grid.output.columns.is_empty() => {
                grid.filter_bar(ui);
                ui.add_space(2.0);
                grid.table(ui, self.id, app);
            }
            Some(grid) => {
                ui.add_space(12.0);
                ui.label(
                    RichText::new(match grid.output.rows_affected {
                        Some(n) => format!("✔ Statement executed: {n} row(s) affected."),
                        None => "✔ Statement executed.".to_owned(),
                    })
                    .size(15.0),
                );
            }
            None if self.error.is_none() => {
                ui.centered_and_justified(|ui| {
                    let text = if app.connected().is_none() {
                        "Connect to a database, then press Run."
                    } else if self.draft.sql.trim().is_empty() {
                        "Write a query in the editor above, then press Run (Ctrl+Enter)."
                    } else {
                        "Press Run (Ctrl+Enter) to see results."
                    };
                    ui.label(RichText::new(text).size(15.0).weak());
                });
            }
            None => {}
        }
    }

    /// Debug-build UI automation (see `ui::devtools`).
    #[cfg(debug_assertions)]
    pub fn dev_action(&mut self, action: &str, app: &mut AppContext) {
        if let Some(sql) = action.strip_prefix("sql=") {
            self.draft.sql = sql.to_owned();
            return;
        }
        match action {
            "run" => self.run(app),
            "editsql" => self.show_editor = !self.show_editor,
            "inspect" => {
                if let Some(g) = &mut self.grid {
                    g.inspected = g.first_visible();
                }
            }
            "writemode" => self.draft.read_only = false,
            _ => {}
        }
    }
}

/// A file-name-safe version of a title.
fn file_stem(title: &str) -> String {
    let s: String = title
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let s = s.trim_matches('_');
    if s.is_empty() {
        "query".into()
    } else {
        s.into()
    }
}

impl ToolTab for QueryDashboardTab {
    fn id(&self) -> TabId {
        self.id
    }

    fn title(&self) -> String {
        match self.draft.name.trim() {
            "" => "Untitled query".into(),
            n => n.into(),
        }
    }

    fn icon(&self) -> &'static str {
        "🔍"
    }

    fn badge(&self) -> TabBadge {
        TabBadge::Query
    }

    fn tooltip(&self) -> String {
        let mut t = self.title();
        if !self.draft.folder.is_empty() {
            t.push_str(&format!(" · {}", self.draft.folder));
        }
        if !self.draft.description.is_empty() {
            t.push_str(&format!("\n{}", self.draft.description));
        }
        t.push_str(if self.draft.read_only {
            "\nRead-only"
        } else {
            "\nWrite mode"
        });
        t
    }

    fn busy(&self) -> bool {
        self.running.is_some()
    }

    fn dirty(&self) -> bool {
        match &self.saved_name {
            None => !self.draft.sql.trim().is_empty(),
            Some(_) => self.draft != self.baseline,
        }
    }

    fn ui(&mut self, ui: &mut Ui, app: &mut AppContext) {
        self.recompile();
        if ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Enter)) {
            self.run(app);
        }
        if ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::S))
            && app.queries.load_error().is_none()
        {
            self.save(app);
        }

        egui::Panel::top(("query-top", self.id))
            .frame(Frame::NONE.inner_margin(Margin {
                left: 0,
                right: 8,
                top: 0,
                bottom: 4,
            }))
            .show(ui, |ui| {
                self.header(ui, app);
                if self.show_editor {
                    ui.add_space(4.0);
                    self.editor(ui, app);
                }
                ui.add_space(4.0);
                self.parameters(ui);
                ui.add_space(2.0);
                self.run_bar(ui, app);
            });
        egui::Panel::bottom(("query-footer", self.id))
            .frame(Frame::NONE.inner_margin(Margin::symmetric(0, 4)))
            .show(ui, |ui| self.footer(ui, app));
        if self.grid.as_ref().is_some_and(|g| g.inspected.is_some()) {
            egui::Panel::right(("query-inspector", self.id))
                .resizable(true)
                .default_size(380.0)
                .size_range(240.0..=900.0)
                .show(ui, |ui| {
                    if let Some(g) = &mut self.grid {
                        g.inspector(ui, app);
                    }
                });
        }
        egui::CentralPanel::default()
            .frame(
                Frame::NONE
                    .inner_margin(Margin {
                        left: 0,
                        right: 8,
                        top: 4,
                        bottom: 0,
                    })
                    .corner_radius(CornerRadius::ZERO),
            )
            .show(ui, |ui| self.results(ui, app));

        if self.running.is_some() {
            // Keep the elapsed-time counter moving.
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(100));
        }
    }

    fn on_db_event(&mut self, event: &mut Option<DbEvent>, app: &mut AppContext) {
        let Some(DbEvent::QueryFinished { tab, request, .. }) = event else {
            return;
        };
        if *tab != self.id {
            return;
        }
        let request = *request;
        let Some(DbEvent::QueryFinished { result, .. }) = event.take() else {
            return;
        };
        if self.running != Some(request) {
            // A stale run (cancelled, or superseded by a reconnect).
            return;
        }
        self.running = None;
        self.run_started = None;
        match result {
            Ok(output) => {
                let rows = output.rows.len();
                app.status = format!(
                    "\"{}\": {rows} row{} in {}",
                    self.title(),
                    if rows == 1 { "" } else { "s" },
                    fmt_duration(output.elapsed)
                );
                self.error = None;
                self.grid = Some(DataTable::new(*output, request));
            }
            Err(e) => {
                app.status = format!("\"{}\" failed", self.title());
                self.error = Some(e);
            }
        }
    }

    fn on_connection(&mut self, change: ConnectionChange, _app: &mut AppContext) {
        if change == ConnectionChange::Disconnected && self.running.is_some() {
            self.running = None;
            self.run_started = None;
            self.error = Some("The connection was closed while the query was running.".into());
        }
    }

    fn on_queries_changed(&mut self, change: &QueryStoreChange, app: &mut AppContext) {
        let linked = |name: &str| {
            self.saved_name
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(name))
        };
        match change {
            QueryStoreChange::Saved { old_name, name } => {
                let was = old_name.as_deref().unwrap_or(name);
                if !linked(was) {
                    return;
                }
                self.saved_name = Some(name.clone());
                // Another tab (or this one) saved it: follow along unless we
                // have our own unsaved edits.
                if let Some(q) = app.queries.find(name).cloned()
                    && (self.draft == self.baseline || self.draft == q)
                {
                    self.draft = q.clone();
                    self.baseline = q;
                }
            }
            QueryStoreChange::Renamed { old_name, name } => {
                if linked(old_name) {
                    self.saved_name = Some(name.clone());
                    if self.draft.name.eq_ignore_ascii_case(old_name) {
                        self.draft.name = name.clone();
                    }
                    self.baseline.name = name.clone();
                }
            }
            QueryStoreChange::Deleted(name) => {
                if linked(name) {
                    self.saved_name = None;
                }
            }
        }
    }

    fn on_close(&mut self, app: &mut AppContext) {
        self.cancel(app);
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inputs_follow_the_template() {
        let mut tab =
            QueryDashboardTab::new_draft(1, "t".into(), "select {{a:int=5}}, {{b}}".into());
        assert_eq!(tab.inputs.get("a").map(String::as_str), Some("5"));
        tab.inputs.insert("a".into(), "7".into());
        tab.draft.sql = "select {{a:int=5}}, {{c:bool}}".into();
        tab.recompile();
        // `a` keeps the typed value, `b` is gone, `c` gets its default.
        assert_eq!(tab.inputs.get("a").map(String::as_str), Some("7"));
        assert!(!tab.inputs.contains_key("b"));
        assert_eq!(tab.inputs.get("c").map(String::as_str), Some("false"));
        tab.reset_defaults();
        assert_eq!(tab.inputs.get("a").map(String::as_str), Some("5"));
    }

    #[test]
    fn invalid_inputs_are_reported_per_field() {
        let mut tab =
            QueryDashboardTab::new_draft(1, "t".into(), "select {{n:int}}, {{d:date}}".into());
        tab.inputs.insert("n".into(), "x".into());
        tab.inputs.insert("d".into(), "2024-01-01".into());
        let errors = tab.input_errors();
        assert_eq!(errors.keys().collect::<Vec<_>>(), ["n"]);
    }

    #[test]
    fn dirty_tracking() {
        let q = SavedQuery::new("q", "select 1");
        let mut tab = QueryDashboardTab::from_saved(1, q);
        assert!(!tab.dirty());
        tab.draft.sql.push_str(" + 1");
        assert!(tab.dirty());
        tab.revert();
        assert!(!tab.dirty());
        let draft = QueryDashboardTab::new_draft(2, String::new(), String::new());
        assert!(!draft.dirty());
        assert_eq!(draft.title(), "Untitled query");
    }

    #[test]
    fn file_stems_are_safe() {
        assert_eq!(file_stem("Big orders / 2024"), "Big_orders___2024");
        assert_eq!(file_stem("///"), "query");
    }
}
