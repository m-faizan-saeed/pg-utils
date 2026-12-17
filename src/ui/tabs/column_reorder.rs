//! The Column Reorderer tool: table introspection, drag-and-drop column
//! order, migration script generation, dry run and execution.

use std::any::Any;
use std::time::Duration;

use egui::text::LayoutJob;
use egui::{
    Align, Color32, CornerRadius, FontId, Frame, Id, Layout, Margin, RichText, ScrollArea, Stroke,
    TextEdit, Ui,
};

use super::{
    AMBER, AppContext, ConnectionChange, GREEN, RED, SaveFile, TabBadge, TabId, ToolKind, ToolTab,
    error_frame,
};
use crate::db::{DbCommand, DbEvent, ScriptKind};
use crate::model::{TableMetadata, TableSummary};
use crate::sql::alignment::{layout_for_order, optimized_order};
use crate::sql::generator::{new_table_name, unsupported_reason};
use crate::sql::warnings::{SafetyWarning, Severity, analyze, human_bytes, human_count};
use crate::sql::{Finish, GenerateOptions, generate_migration};
use crate::ui::highlight::highlight_sql;
use crate::ui::reorder::column_list;

struct Banner {
    ok: bool,
    title: String,
    detail: String,
}

/// State of the "Execute migration" confirmation dialog.
#[derive(Default)]
struct Confirm {
    backup_acknowledged: bool,
    typed_name: String,
}

pub struct ColumnReorderTab {
    id: TabId,
    selected: Option<TableSummary>,
    meta: Option<TableMetadata>,
    table_loading: bool,
    table_error: Option<String>,
    order: Vec<usize>,
    script: Result<String, String>,
    warnings: Vec<SafetyWarning>,
    /// Highlighted script, keyed by (script hash, dark mode).
    sql_job: Option<(u64, LayoutJob)>,
    running: Option<ScriptKind>,
    banner: Option<Banner>,
    confirm: Option<Confirm>,
}

impl ColumnReorderTab {
    pub fn new(id: TabId) -> Self {
        Self {
            id,
            selected: None,
            meta: None,
            table_loading: false,
            table_error: None,
            order: Vec::new(),
            script: Err(String::new()),
            warnings: Vec::new(),
            sql_job: None,
            running: None,
            banner: None,
            confirm: None,
        }
    }

    pub fn selected(&self) -> Option<&TableSummary> {
        self.selected.as_ref()
    }

    /// Remember a table to open once connected (`--table`).
    pub fn preselect(&mut self, table: TableSummary) {
        self.selected = Some(table);
    }

    /// Load `table`'s metadata (when connected).
    pub fn select_table(&mut self, table: TableSummary, app: &mut AppContext) {
        if app.connected().is_some() {
            app.db.send(DbCommand::LoadTable {
                schema: table.schema.clone(),
                name: table.name.clone(),
            });
            self.table_loading = true;
        }
        self.selected = Some(table);
        self.table_error = None;
        self.banner = None;
    }

    /// The table is selected but its metadata hasn't arrived yet.
    pub fn waiting_for_table(&self, app: &AppContext) -> bool {
        app.connected().is_some()
            && self.selected.is_some()
            && self.meta.is_none()
            && self.table_error.is_none()
    }

    fn reset(&mut self, app: &AppContext) {
        self.selected = None;
        self.meta = None;
        self.order.clear();
        self.table_error = None;
        self.banner = None;
        self.regenerate(app);
    }

    fn options(app: &AppContext, finish: Finish) -> GenerateOptions {
        GenerateOptions {
            finish,
            verify_row_count: app.verify_row_count,
        }
    }

    /// Rebuild the script and warnings after any change to table/order/options.
    fn regenerate(&mut self, app: &AppContext) {
        let Some(meta) = &self.meta else {
            self.script = Err(String::new());
            self.warnings.clear();
            return;
        };
        self.script = generate_migration(meta, &self.order, &Self::options(app, Finish::Commit))
            .map_err(|e| e.to_string());
        let user = app.connected().map(|c| c.user.as_str());
        self.warnings = analyze(meta, &self.order, user);
    }

    fn has_danger(&self) -> bool {
        self.warnings.iter().any(|w| w.severity == Severity::Danger)
    }

    fn copy_script(&mut self, ctx: &egui::Context, app: &mut AppContext) {
        let Ok(sql) = &self.script else { return };
        app.copy_text(ctx, sql.clone());
        app.status = "Script copied to clipboard".into();
        app.toasts.success("Script copied to clipboard");
    }

    fn save_script(&mut self, ctx: &egui::Context, app: &AppContext) {
        let (Ok(sql), Some(meta)) = (&self.script, &self.meta) else {
            return;
        };
        let file_name = format!("reorder_{}_{}.sql", meta.schema, meta.name).replace(
            |c: char| !(c.is_alphanumeric() || matches!(c, '_' | '-' | '.')),
            "_",
        );
        app.save_file(
            ctx,
            SaveFile {
                title: "Save migration script",
                file_name,
                filter_name: "SQL script",
                extensions: &["sql"],
                contents: sql.clone(),
            },
        );
    }

    fn start_dry_run(&mut self, app: &mut AppContext) {
        let Some(meta) = &self.meta else { return };
        match generate_migration(meta, &self.order, &Self::options(app, Finish::Rollback)) {
            Ok(sql) => {
                self.banner = None;
                self.running = Some(ScriptKind::DryRun);
                app.status = "Dry run in progress…".into();
                app.db.send(DbCommand::RunScript {
                    kind: ScriptKind::DryRun,
                    sql,
                });
            }
            Err(e) => self.script = Err(e.to_string()),
        }
    }

    fn start_migration(&mut self, app: &mut AppContext) {
        let Ok(sql) = self.script.clone() else { return };
        self.banner = None;
        self.running = Some(ScriptKind::Migration);
        app.status = "Migration in progress…".into();
        app.db.send(DbCommand::RunScript {
            kind: ScriptKind::Migration,
            sql,
        });
    }

    fn center(&mut self, ui: &mut Ui, app: &mut AppContext) {
        if app.connected().is_none() && self.meta.is_none() {
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new("Connect to a PostgreSQL database to get started.")
                        .size(16.0)
                        .weak(),
                );
            });
            return;
        }
        if self.table_loading && self.meta.is_none() {
            ui.centered_and_justified(|ui| ui.spinner());
            return;
        }
        if let Some(e) = &self.table_error {
            error_frame(ui, "Could not load table", e);
            return;
        }
        let Some(meta) = &self.meta else {
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new("Select a table on the left.")
                        .size(16.0)
                        .weak(),
                );
            });
            return;
        };

        ui.horizontal(|ui| {
            ui.heading(format!("{}.{}", meta.schema, meta.name));
            if self.table_loading {
                ui.spinner();
            }
        });
        ui.horizontal_wrapped(|ui| {
            let rows = if meta.estimated_rows < 0.0 {
                "unknown (not analyzed)".to_owned()
            } else {
                human_count(meta.estimated_rows)
            };
            ui.label(format!(
                "≈ {rows} rows · {} · {} columns · {} constraints · {} indexes · {} triggers · {} dependent views · owner {}",
                human_bytes(meta.total_bytes),
                meta.columns.len(),
                meta.constraints.len(),
                meta.indexes.len(),
                meta.triggers.len(),
                meta.dependent_views.len(),
                meta.owner
            ));
        });

        let blocked = unsupported_reason(meta).is_some();
        let mut changed = false;
        ui.horizontal(|ui| {
            let original: Vec<usize> = (0..meta.columns.len()).collect();
            if ui
                .add_enabled(self.order != original, egui::Button::new("↺ Reset Order"))
                .on_hover_text("Restore the current physical column order")
                .clicked()
            {
                self.order = original;
                changed = true;
            }
            if ui
                .add_enabled(!blocked, egui::Button::new("⚡ Auto-Optimize Alignment (Byte Padding)"))
                .on_hover_text(
                    "Order fixed-width columns from 8-byte to 1-byte alignment, followed by \
                     variable-length columns, minimizing alignment padding in every row. \
                     Columns within each group keep their relative order.",
                )
                .clicked()
            {
                let optimized = optimized_order(meta, &self.order);
                if optimized != self.order {
                    self.order = optimized;
                    changed = true;
                }
            }
            let now = layout_for_order(meta, &(0..meta.columns.len()).collect::<Vec<_>>());
            let new = layout_for_order(meta, &self.order);
            let approx = if now.estimated || new.estimated { "≈" } else { "" };
            let text = format!(
                "Alignment padding: {approx}{} B/row now, {approx}{} B/row with the new order",
                now.padding_bytes, new.padding_bytes
            );
            let color = if new.padding_bytes < now.padding_bytes {
                GREEN
            } else if new.padding_bytes > now.padding_bytes {
                AMBER
            } else {
                ui.visuals().weak_text_color()
            };
            ui.label(RichText::new(text).color(color)).on_hover_text(
                "Estimated assuming no NULLs; variable-length widths come from pg_stats.avg_width when the table was analyzed.",
            );
        });
        ui.separator();

        if let Some(reason) = unsupported_reason(meta) {
            error_frame(ui, "This table can't be reordered", &reason);
            return;
        }

        ScrollArea::vertical()
            .id_salt("columns")
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                if column_list(ui, meta, &mut self.order) {
                    changed = true;
                }
            });

        if changed {
            self.banner = None;
            self.regenerate(app);
        }
    }

    fn migration_panel(&mut self, ui: &mut Ui, app: &mut AppContext) {
        ui.heading("Migration script");
        ui.add_space(2.0);

        if self.meta.is_none() {
            ui.label(RichText::new("Select a table to generate a migration.").weak());
            return;
        }

        // Safety warnings.
        if !self.warnings.is_empty() {
            egui::CollapsingHeader::new(
                RichText::new(format!("Safety checks ({})", self.warnings.len())).strong(),
            )
            .id_salt("warnings")
            .default_open(true)
            .show(ui, |ui| {
                ScrollArea::vertical()
                    .id_salt("warnings-scroll")
                    .max_height(220.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for w in &self.warnings {
                            warning_row(ui, w);
                        }
                    });
            });
        }

        ui.horizontal(|ui| {
            if ui
                .checkbox(&mut app.verify_row_count, "Verify row count after copy")
                .on_hover_text("Adds a check that aborts the transaction unless the new table holds exactly as many rows as the old one.")
                .changed()
            {
                self.regenerate(app);
            }
        });

        let has_script = self.script.is_ok();
        let connected = app.connected().is_some();
        let idle = self.running.is_none();
        let ctx = ui.ctx().clone();
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(has_script, egui::Button::new("📋 Copy")).clicked() {
                self.copy_script(&ctx, app);
            }
            if ui.add_enabled(has_script, egui::Button::new("💾 Save .sql…")).clicked() {
                self.save_script(&ctx, app);
            }
            ui.separator();
            let dry = ui
                .add_enabled(has_script && connected && idle, egui::Button::new("✔ Dry Run / Validate"))
                .on_hover_text(
                    "Runs the complete script inside a transaction and then ROLLBACK. Validates syntax, \
                     dependencies and data, but takes the same locks and does the same work as the real \
                     migration while it runs.",
                );
            if dry.clicked() {
                self.start_dry_run(app);
            }
            let danger = self.has_danger();
            let exec = ui
                .add_enabled(
                    has_script && connected && idle && !danger,
                    egui::Button::new(RichText::new("⚠ Execute Migration…").color(Color32::WHITE))
                        .fill(Color32::from_rgb(0xb0, 0x30, 0x30)),
                )
                .on_disabled_hover_text(if danger {
                    "Resolve the DANGER items first (a dry run shows the exact error)."
                } else {
                    "Connect and generate a script first."
                });
            if exec.clicked() {
                self.confirm = Some(Confirm::default());
            }
        });

        if let Some(kind) = self.running {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(match kind {
                    ScriptKind::DryRun => "Dry run in progress…",
                    ScriptKind::Migration => "Migration in progress… the table is locked.",
                });
                if ui.button("Cancel").on_hover_text("Ask the server to cancel the running statement; the transaction is rolled back.").clicked() {
                    app.db.cancel_running_query();
                }
            });
        }

        let mut close_banner = false;
        if let Some(b) = &self.banner {
            let (fill, stroke) = if b.ok {
                (
                    Color32::from_rgb(0x20, 0x60, 0x30).gamma_multiply(0.35),
                    GREEN,
                )
            } else {
                (
                    Color32::from_rgb(0x70, 0x20, 0x20).gamma_multiply(0.35),
                    RED,
                )
            };
            Frame::new()
                .fill(fill)
                .stroke(Stroke::new(1.0, stroke))
                .corner_radius(CornerRadius::same(4))
                .inner_margin(Margin::same(8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(if b.ok { "✔" } else { "✖" })
                                .color(stroke)
                                .strong(),
                        );
                        ui.label(RichText::new(&b.title).strong());
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.small_button("✖").on_hover_text("Dismiss").clicked() {
                                close_banner = true;
                            }
                        });
                    });
                    ScrollArea::vertical()
                        .id_salt("banner")
                        .max_height(160.0)
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(RichText::new(&b.detail).monospace())
                                    .selectable(true)
                                    .wrap(),
                            );
                        });
                });
        }
        if close_banner {
            self.banner = None;
        }

        ui.add_space(4.0);
        match &self.script {
            Ok(sql) => {
                let dark = ui.visuals().dark_mode;
                let key = {
                    use std::hash::{Hash, Hasher};
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    sql.hash(&mut h);
                    dark.hash(&mut h);
                    h.finish()
                };
                if self.sql_job.as_ref().map(|(k, _)| *k) != Some(key) {
                    let font = FontId::monospace(12.5);
                    self.sql_job = Some((key, highlight_sql(sql, font, dark)));
                }
                let job = self
                    .sql_job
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
                            .id_salt("sql")
                            .auto_shrink([false; 2])
                            .show(ui, |ui| {
                                let mut text: &str = sql.as_str();
                                ui.add(
                                    TextEdit::multiline(&mut text)
                                        .code_editor()
                                        .frame(egui::Frame::NONE)
                                        .desired_width(f32::INFINITY)
                                        .layouter(&mut layouter),
                                );
                            });
                    });
            }
            Err(e) if !e.is_empty() => error_frame(ui, "Cannot generate script", e),
            Err(_) => {}
        }
    }

    fn confirm_dialog(&mut self, ctx: &egui::Context, app: &mut AppContext) {
        let (Some(confirm), Some(meta), Some(info)) = (&mut self.confirm, &self.meta, &app.server)
        else {
            self.confirm = None;
            return;
        };
        let mut execute = false;
        let mut cancel = false;

        let response = egui::Modal::new(Id::unique("confirm-migration")).show(ctx, |ui| {
            ui.set_width(520.0);
            ui.heading("⚠ Execute migration?");
            ui.add_space(6.0);
            ui.label(format!(
                "This rebuilds {}.{} on database \"{}\" at {} as \"{}\". The table and its \
                 dependent views are dropped and recreated in one transaction; reads and writes are \
                 blocked until it commits. A temporary table {} is used.",
                meta.schema, meta.name, info.database, app.endpoint, info.user, new_table_name(meta)
            ));
            ui.add_space(6.0);
            ui.label(
                RichText::new("Make sure you have a recent, tested backup of this database before continuing.")
                    .strong()
                    .color(Color32::from_rgb(0xe0, 0x60, 0x60)),
            );
            ui.add_space(6.0);
            ui.checkbox(&mut confirm.backup_acknowledged, "I have a recent backup and have reviewed the script");
            ui.label(format!("Type the table name ({}) to confirm:", meta.name));
            ui.add(TextEdit::singleline(&mut confirm.typed_name).desired_width(f32::INFINITY));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
                let ok = confirm.backup_acknowledged && confirm.typed_name.trim() == meta.name;
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add_enabled(
                            ok,
                            egui::Button::new(RichText::new("Execute migration").color(Color32::WHITE))
                                .fill(Color32::from_rgb(0xb0, 0x30, 0x30)),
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
            self.start_migration(app);
        } else if cancel {
            self.confirm = None;
        }
    }

    /// Debug-build UI automation (see `ui::devtools`).
    #[cfg(debug_assertions)]
    pub fn dev_action(&mut self, action: &str, app: &mut AppContext) {
        match action {
            "optimize" => {
                if let Some(meta) = &self.meta {
                    self.order = optimized_order(meta, &self.order);
                    self.regenerate(app);
                }
            }
            "reverse" => {
                self.order.reverse();
                self.regenerate(app);
            }
            "dryrun" => self.start_dry_run(app),
            "confirm" => self.confirm = Some(Confirm::default()),
            _ => {}
        }
    }
}

impl ToolTab for ColumnReorderTab {
    fn id(&self) -> TabId {
        self.id
    }

    fn title(&self) -> String {
        ToolKind::ColumnReorder.title().to_owned()
    }

    fn icon(&self) -> &'static str {
        ToolKind::ColumnReorder.icon()
    }

    fn badge(&self) -> TabBadge {
        TabBadge::Tool
    }

    fn tool_kind(&self) -> Option<ToolKind> {
        Some(ToolKind::ColumnReorder)
    }

    fn tooltip(&self) -> String {
        match &self.selected {
            Some(t) => format!("{} · {}.{}", self.title(), t.schema, t.name),
            None => ToolKind::ColumnReorder.description().to_owned(),
        }
    }

    fn busy(&self) -> bool {
        self.running.is_some() || self.table_loading
    }

    fn holds_session(&self) -> bool {
        self.running.is_some()
    }

    fn picks_table(&self) -> bool {
        true
    }

    fn current_table(&self) -> Option<&TableSummary> {
        self.selected.as_ref()
    }

    fn table_locked(&self) -> Option<&'static str> {
        self.running
            .is_some()
            .then_some("A migration is running; the table can change once it finishes.")
    }

    fn pick_table(&mut self, table: TableSummary, app: &mut AppContext) {
        self.select_table(table, app);
    }

    fn ui(&mut self, ui: &mut Ui, app: &mut AppContext) {
        egui::Panel::right(("migration", self.id))
            .resizable(true)
            .default_size(640.0)
            .size_range(360.0..=1400.0)
            .show(ui, |ui| self.migration_panel(ui, app));
        egui::CentralPanel::default()
            .frame(Frame::NONE.inner_margin(Margin {
                left: 0,
                right: 8,
                top: 0,
                bottom: 0,
            }))
            .show(ui, |ui| self.center(ui, app));
    }

    fn modals(&mut self, ctx: &egui::Context, app: &mut AppContext) {
        self.confirm_dialog(ctx, app);
    }

    fn on_db_event(&mut self, event: &mut Option<DbEvent>, app: &mut AppContext) {
        match event.take() {
            Some(DbEvent::TableLoaded(result)) => {
                let wanted = |m: &TableMetadata| {
                    self.selected
                        .as_ref()
                        .is_some_and(|s| s.schema == m.schema && s.name == m.name)
                };
                match result {
                    // A response for a table that is no longer selected.
                    Ok(m) if !wanted(&m) => return,
                    Ok(m) => {
                        app.status = format!(
                            "Loaded {}.{}: {} columns, {} indexes, {} dependent views",
                            m.schema,
                            m.name,
                            m.columns.len(),
                            m.indexes.len(),
                            m.dependent_views.len()
                        );
                        self.order = (0..m.columns.len()).collect();
                        self.meta = Some(*m);
                        self.table_error = None;
                    }
                    Err(e) => {
                        self.meta = None;
                        self.table_error = Some(e);
                    }
                }
                self.table_loading = false;
                self.regenerate(app);
            }
            Some(DbEvent::ScriptFinished { kind, result }) => {
                self.running = None;
                self.banner = Some(match (&kind, result) {
                    (ScriptKind::DryRun, Ok(d)) => Banner {
                        ok: true,
                        title: "Dry run succeeded".into(),
                        detail: format!(
                            "The whole script ran in {} and was rolled back. No changes were made.",
                            fmt_duration(d)
                        ),
                    },
                    (ScriptKind::DryRun, Err(e)) => Banner {
                        ok: false,
                        title: "Dry run failed (rolled back, nothing changed)".into(),
                        detail: e,
                    },
                    (ScriptKind::Migration, Ok(d)) => Banner {
                        ok: true,
                        title: "Migration committed".into(),
                        detail: format!(
                            "Completed in {}. Table metadata reloaded.",
                            fmt_duration(d)
                        ),
                    },
                    (ScriptKind::Migration, Err(e)) => Banner {
                        ok: false,
                        title: "Migration failed and was rolled back".into(),
                        detail: e,
                    },
                });
                if kind == ScriptKind::Migration
                    && let Some(t) = self.selected.clone()
                {
                    let banner = self.banner.take();
                    self.select_table(t, app);
                    self.banner = banner;
                }
                app.status = self
                    .banner
                    .as_ref()
                    .map(|b| b.title.clone())
                    .unwrap_or_default();
            }
            other => *event = other,
        }
    }

    fn on_connection(&mut self, change: ConnectionChange, app: &mut AppContext) {
        match change {
            ConnectionChange::Connected => {
                if let Some(t) = self.selected.clone() {
                    self.select_table(t, app);
                }
            }
            ConnectionChange::Disconnected => {
                self.running = None;
                self.table_loading = false;
            }
            ConnectionChange::TargetChanged => self.reset(app),
        }
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

pub fn fmt_duration(d: Duration) -> String {
    if d.as_secs() >= 60 {
        format!("{}m {:.1}s", d.as_secs() / 60, (d.as_secs_f64() % 60.0))
    } else if d.as_millis() >= 1000 {
        format!("{:.2}s", d.as_secs_f64())
    } else {
        format!("{} ms", d.as_millis())
    }
}

fn warning_row(ui: &mut Ui, w: &SafetyWarning) {
    let (tag, color) = match w.severity {
        Severity::Danger => ("DANGER", RED),
        Severity::Warning => ("WARNING", AMBER),
        Severity::Info => ("INFO", Color32::from_rgb(0x50, 0x90, 0xd0)),
    };
    Frame::new()
        .fill(color.gamma_multiply(0.12))
        .stroke(Stroke::new(1.0, color.gamma_multiply(0.5)))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(6, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_top(|ui| {
                ui.label(RichText::new(tag).small().strong().color(color));
                ui.add(egui::Label::new(&w.message).wrap());
            });
        });
    ui.add_space(2.0);
}
