//! `eframe::App` implementation: state, layout and wiring to the DB worker.

use std::path::PathBuf;
use std::time::Duration;

use egui::text::LayoutJob;
use egui::{
    Align, Color32, CornerRadius, FontId, Frame, Id, Layout, Margin, RichText, ScrollArea, Stroke,
    TextEdit, Ui,
};
use serde::{Deserialize, Serialize};
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use super::highlight::highlight_sql;
use super::reorder::column_list;
use crate::config::{ConnectionStore, SaveOutcome, SavedConnection};
use crate::db::{
    self, ConnectionParams, DbCommand, DbEvent, DbHandle, ScriptKind, ServerInfo, SslMode,
};
use crate::model::{TableMetadata, TableSummary};
use crate::sql::alignment::{layout_for_order, optimized_order};
use crate::sql::generator::{new_table_name, unsupported_reason};
use crate::sql::warnings::{SafetyWarning, Severity, analyze, human_bytes, human_count};
use crate::sql::{Finish, GenerateOptions, generate_migration};

/// Settings remembered between runs (never the password).
#[derive(Serialize, Deserialize)]
#[serde(default)]
struct Persisted {
    connection: ConnectionParams,
    verify_row_count: bool,
    /// Name of the saved connection used last.
    last_connection: Option<String>,
    theme: ThemeChoice,
}

/// Light / dark / follow-the-OS appearance, remembered between runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum ThemeChoice {
    Light,
    Dark,
    #[default]
    System,
}

impl ThemeChoice {
    const ALL: [Self; 3] = [Self::Light, Self::Dark, Self::System];

    fn label(self) -> &'static str {
        match self {
            Self::Light => "☀ Light",
            Self::Dark => "🌙 Dark",
            Self::System => "💻 System",
        }
    }

    fn tooltip(self) -> &'static str {
        match self {
            Self::Light => "Always use the light theme",
            Self::Dark => "Always use the dark theme",
            Self::System => "Follow the operating system's light/dark setting",
        }
    }

    fn preference(self) -> egui::ThemePreference {
        match self {
            Self::Light => egui::ThemePreference::Light,
            Self::Dark => egui::ThemePreference::Dark,
            Self::System => egui::ThemePreference::System,
        }
    }
}

impl Default for Persisted {
    fn default() -> Self {
        Self {
            connection: ConnectionParams::default(),
            verify_row_count: true,
            last_connection: None,
            theme: ThemeChoice::System,
        }
    }
}

/// Launch-time settings from libpq environment variables and command-line flags.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StartupOptions {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub database: Option<String>,
    pub user: Option<String>,
    pub password: Option<String>,
    pub ssl_mode: Option<SslMode>,
    /// Connect immediately (`--connect`).
    pub connect: bool,
    /// Open this table once connected (`--table schema.name`).
    pub table: Option<TableSummary>,
    /// Use this saved connection (`--connection NAME`).
    pub connection: Option<String>,
    /// Connections file location (`--connections FILE`).
    pub connections_file: Option<PathBuf>,
}

pub const USAGE: &str = "\
Usage: pg-column-reorder [OPTIONS]

  --connection NAME      connect with the saved connection NAME
  --connect              connect on startup with the last used / environment settings
  --table SCHEMA.TABLE   open this table once connected (implies --connect;
                         a name without a schema means public)
  --connections FILE     saved connections file (default: $PG_REORDER_CONNECTIONS,
                         else <config dir>/pg-column-reorder/connections.toml)
  -h, --help             show this help

Connection fields are prefilled from the standard libpq environment variables
PGHOST, PGPORT, PGDATABASE, PGUSER, PGPASSWORD and PGSSLMODE
(disable | prefer | require | verify-full). --connection takes precedence.";

impl StartupOptions {
    /// Parse `args` (without the program name) and an environment lookup.
    pub fn parse(
        args: impl IntoIterator<Item = String>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        let mut o = Self {
            host: env("PGHOST"),
            port: env("PGPORT").and_then(|p| p.trim().parse().ok()),
            database: env("PGDATABASE"),
            user: env("PGUSER"),
            password: env("PGPASSWORD"),
            ssl_mode: env("PGSSLMODE").and_then(|m| match m.trim() {
                "disable" => Some(SslMode::Disable),
                "allow" | "prefer" => Some(SslMode::Prefer),
                "require" | "verify-ca" => Some(SslMode::Require),
                "verify-full" => Some(SslMode::VerifyFull),
                _ => None,
            }),
            ..Self::default()
        };
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--connect" => o.connect = true,
                "--connection" => {
                    let name = args.next().ok_or("--connection needs a name")?;
                    o.connection = Some(name);
                    o.connect = true;
                }
                "--connections" => {
                    let file = args.next().ok_or("--connections needs a file path")?;
                    o.connections_file = Some(PathBuf::from(file));
                }
                "--table" => {
                    let value = args.next().ok_or("--table needs a value")?;
                    let (schema, name) = match value.split_once('.') {
                        Some((s, n)) if !s.is_empty() && !n.is_empty() => {
                            (s.to_owned(), n.to_owned())
                        }
                        None if !value.is_empty() => ("public".to_owned(), value.clone()),
                        _ => return Err(format!("invalid table name: {value}")),
                    };
                    o.table = Some(TableSummary { schema, name });
                    o.connect = true;
                }
                "-h" | "--help" => return Err(String::new()),
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        Ok(o)
    }

    fn apply(&self, p: &mut ConnectionParams) {
        if let Some(v) = &self.host {
            p.host = v.clone();
        }
        if let Some(v) = self.port {
            p.port = v;
        }
        if let Some(v) = &self.database {
            p.database = v.clone();
        }
        if let Some(v) = &self.user {
            p.user = v.clone();
        }
        if let Some(v) = &self.password {
            p.password = v.clone();
        }
        if let Some(v) = self.ssl_mode {
            p.ssl_mode = v;
        }
    }
}

enum ConnState {
    Disconnected,
    Connecting,
    Connected(ServerInfo),
}

struct Banner {
    ok: bool,
    title: String,
    detail: String,
}

/// Host/port/database/user: what identifies "the same database".
fn target_of(p: &ConnectionParams) -> (String, u16, String, String) {
    (
        p.host.trim().to_lowercase(),
        p.port,
        p.database.trim().to_owned(),
        p.user.trim().to_owned(),
    )
}

enum ConnectionAction {
    Connect(String),
    Load(String),
    Duplicate(String),
    AskDelete(String),
    New,
}

/// State of the "Execute migration" confirmation dialog.
#[derive(Default)]
struct Confirm {
    backup_acknowledged: bool,
    typed_name: String,
}

enum FileEvent {
    Saved(PathBuf),
    Failed(String),
}

pub struct ReorderApp {
    runtime: Handle,
    db: DbHandle,
    events: mpsc::UnboundedReceiver<DbEvent>,
    file_tx: mpsc::UnboundedSender<FileEvent>,
    file_rx: mpsc::UnboundedReceiver<FileEvent>,

    persisted: Persisted,
    conn: ConnState,
    conn_error: Option<String>,

    store: ConnectionStore,
    /// Saved connection currently loaded in the connection bar.
    active_connection: Option<String>,
    /// "Name" field of the connection bar.
    connection_name: String,
    save_password: bool,
    /// Saved connection awaiting delete confirmation.
    delete_request: Option<String>,
    /// Target of the most recent connect request; switching to another
    /// database clears the table explorer.
    last_target: Option<(String, u16, String, String)>,

    tables: Vec<TableSummary>,
    tables_loading: bool,
    table_filter: String,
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
    clipboard: Option<arboard::Clipboard>,
    status: String,
    #[cfg(debug_assertions)]
    dev: Option<super::devtools::DevScript>,
}

impl ReorderApp {
    pub fn new(cc: &eframe::CreationContext<'_>, runtime: Handle, startup: StartupOptions) -> Self {
        super::configure_fonts(&cc.egui_ctx);

        let mut persisted: Persisted = cc
            .storage
            .and_then(|s| eframe::get_value(s, eframe::APP_KEY))
            .unwrap_or_default();
        cc.egui_ctx.set_theme(persisted.theme.preference());

        let store_path = startup
            .connections_file
            .clone()
            .or_else(ConnectionStore::default_path)
            .unwrap_or_else(|| PathBuf::from(crate::config::FILE_NAME));
        let (store, store_warnings) = ConnectionStore::load(store_path);
        let mut conn_error = store
            .load_error()
            .map(|e| format!("Saved connections not loaded: {e}"));
        if conn_error.is_none() && !store_warnings.is_empty() {
            conn_error = Some(format!("Saved connections: {}", store_warnings.join("; ")));
        }

        // Precedence: last form state < last saved connection < PG* env vars
        // < --connection NAME.
        let mut active_connection = None;
        if let Some(c) = persisted
            .last_connection
            .as_deref()
            .and_then(|n| store.find(n))
        {
            persisted.connection = c.to_params();
            active_connection = Some(c.name.clone());
        }
        startup.apply(&mut persisted.connection);
        let mut connect = startup.connect;
        if let Some(name) = &startup.connection {
            match store.find(name) {
                Some(c) => {
                    persisted.connection = c.to_params();
                    active_connection = Some(c.name.clone());
                }
                None => {
                    conn_error = Some(format!("No saved connection named \"{name}\"."));
                    connect = false;
                }
            }
        }
        let save_password = active_connection
            .as_deref()
            .and_then(|n| store.find(n))
            .is_some_and(|c| c.password.is_some());

        let ctx = cc.egui_ctx.clone();
        let (db, events) = db::spawn_worker(&runtime, move || ctx.request_repaint());
        let (file_tx, file_rx) = mpsc::unbounded_channel();

        let mut app = Self {
            runtime,
            db,
            events,
            file_tx,
            file_rx,
            persisted,
            conn: ConnState::Disconnected,
            conn_error,
            connection_name: active_connection.clone().unwrap_or_default(),
            active_connection,
            save_password,
            delete_request: None,
            last_target: None,
            store,
            tables: Vec::new(),
            tables_loading: false,
            table_filter: String::new(),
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
            clipboard: None,
            status: "Not connected".into(),
            #[cfg(debug_assertions)]
            dev: super::devtools::DevScript::from_env(),
        };
        // Opened once the connection is up (see the `Connected` event).
        app.selected = startup.table;
        if connect {
            app.request_connect();
        }
        app
    }

    fn request_connect(&mut self) {
        let p = self.persisted.connection.clone();
        if p.host.trim().is_empty() || p.port == 0 || p.user.trim().is_empty() {
            self.conn_error = Some("Host, port and user are required.".into());
        } else {
            let target = target_of(&p);
            if self.last_target.as_ref().is_some_and(|t| *t != target) {
                self.reset_database_state();
            }
            self.last_target = Some(target);
            self.conn = ConnState::Connecting;
            self.conn_error = None;
            self.status = format!("Connecting to {}:{}…", p.host, p.port);
            self.db.send(DbCommand::Connect(p));
        }
    }

    /// Forget everything that belongs to the previous database.
    fn reset_database_state(&mut self) {
        self.tables.clear();
        self.selected = None;
        self.meta = None;
        self.order.clear();
        self.table_error = None;
        self.banner = None;
        self.regenerate();
    }

    // ---- saved connections ------------------------------------------------------

    /// Load a saved connection into the connection bar.
    fn load_saved(&mut self, name: &str) -> bool {
        let Some(saved) = self.store.find(name).cloned() else {
            self.conn_error = Some(format!("No saved connection named \"{name}\"."));
            return false;
        };
        let mut params = saved.to_params();
        // Keep a password typed for this same database if none is saved.
        if saved.password.is_none() && target_of(&self.persisted.connection) == target_of(&params) {
            params.password = self.persisted.connection.password.clone();
        }
        self.persisted.connection = params;
        self.persisted.last_connection = Some(saved.name.clone());
        self.connection_name = saved.name.clone();
        self.active_connection = Some(saved.name);
        self.save_password = saved.password.is_some();
        self.conn_error = None;
        true
    }

    fn save_connection(&mut self) {
        let params = self.persisted.connection.clone();
        if params.host.trim().is_empty() || params.user.trim().is_empty() || params.port == 0 {
            self.conn_error = Some("Host, port and user are required to save a connection.".into());
            return;
        }
        let name = match self.connection_name.trim() {
            "" => SavedConnection::default_name(&params),
            n => n.to_owned(),
        };
        let saved = SavedConnection::from_params(&name, &params, self.save_password);
        match self.store.upsert(self.active_connection.as_deref(), saved) {
            Ok(outcome) => {
                self.status = format!(
                    "{} connection \"{name}\" in {}",
                    if outcome == SaveOutcome::Added {
                        "Saved"
                    } else {
                        "Updated"
                    },
                    self.store.path().display()
                );
                self.connection_name = name.clone();
                self.persisted.last_connection = Some(name.clone());
                self.active_connection = Some(name);
                self.conn_error = None;
            }
            Err(e) => self.conn_error = Some(format!("Could not save the connection: {e}")),
        }
    }

    fn apply_connection_action(&mut self, action: ConnectionAction) {
        match action {
            ConnectionAction::Connect(name) => {
                if self.load_saved(&name) {
                    // Works while connected too: the worker replaces the session.
                    self.request_connect();
                }
            }
            ConnectionAction::Load(name) => {
                self.load_saved(&name);
            }
            ConnectionAction::Duplicate(name) => {
                if self.load_saved(&name) {
                    self.active_connection = None;
                    self.connection_name = format!("{name} (copy)");
                    self.status = "Change the database or user, then Save the copy.".into();
                }
            }
            ConnectionAction::AskDelete(name) => self.delete_request = Some(name),
            ConnectionAction::New => {
                self.persisted.connection = ConnectionParams::default();
                self.active_connection = None;
                self.connection_name.clear();
                self.save_password = false;
                self.conn_error = None;
            }
        }
    }

    fn connected(&self) -> Option<&ServerInfo> {
        match &self.conn {
            ConnState::Connected(info) => Some(info),
            _ => None,
        }
    }

    fn options(&self, finish: Finish) -> GenerateOptions {
        GenerateOptions {
            finish,
            verify_row_count: self.persisted.verify_row_count,
        }
    }

    /// Rebuild the script and warnings after any change to table/order/options.
    fn regenerate(&mut self) {
        let Some(meta) = &self.meta else {
            self.script = Err(String::new());
            self.warnings.clear();
            return;
        };
        self.script = generate_migration(meta, &self.order, &self.options(Finish::Commit))
            .map_err(|e| e.to_string());
        let user = self.connected().map(|c| c.user.as_str());
        self.warnings = analyze(meta, &self.order, user);
    }

    fn has_danger(&self) -> bool {
        self.warnings.iter().any(|w| w.severity == Severity::Danger)
    }

    fn select_table(&mut self, table: TableSummary) {
        self.db.send(DbCommand::LoadTable {
            schema: table.schema.clone(),
            name: table.name.clone(),
        });
        self.selected = Some(table);
        self.table_loading = true;
        self.table_error = None;
        self.banner = None;
    }

    fn reload_tables(&mut self) {
        self.tables_loading = true;
        self.db.send(DbCommand::ListTables);
    }

    // ---- events -----------------------------------------------------------------

    fn handle_events(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            match event {
                DbEvent::Connected(info) => {
                    self.status = format!(
                        "Connected to {} as {} (PostgreSQL {})",
                        info.database, info.user, info.version
                    );
                    self.conn = ConnState::Connected(info);
                    self.conn_error = None;
                    self.reload_tables();
                    if let Some(t) = self.selected.clone() {
                        self.select_table(t);
                    }
                }
                DbEvent::ConnectFailed(e) => {
                    self.conn = ConnState::Disconnected;
                    self.status = "Connection failed".into();
                    self.conn_error = Some(e);
                }
                DbEvent::Disconnected(reason) => {
                    self.conn = ConnState::Disconnected;
                    self.running = None;
                    self.tables_loading = false;
                    self.table_loading = false;
                    self.status = "Disconnected".into();
                    if let Some(r) = reason {
                        self.conn_error = Some(format!("Connection lost: {r}"));
                    }
                }
                DbEvent::Tables(result) => {
                    self.tables_loading = false;
                    match result {
                        Ok(t) => {
                            self.status = format!("{} tables", t.len());
                            self.tables = t;
                        }
                        Err(e) => self.conn_error = Some(format!("Listing tables failed: {e}")),
                    }
                }
                DbEvent::TableLoaded(result) => {
                    let wanted = |m: &TableMetadata| {
                        self.selected
                            .as_ref()
                            .is_some_and(|s| s.schema == m.schema && s.name == m.name)
                    };
                    match result {
                        // A response for a table that is no longer selected.
                        Ok(m) if !wanted(&m) => continue,
                        Ok(m) => {
                            self.status = format!(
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
                    self.regenerate();
                }
                DbEvent::ScriptFinished { kind, result } => {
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
                        self.select_table(t);
                        self.banner = banner;
                    }
                    self.status = self
                        .banner
                        .as_ref()
                        .map(|b| b.title.clone())
                        .unwrap_or_default();
                }
            }
        }

        while let Ok(event) = self.file_rx.try_recv() {
            match event {
                FileEvent::Saved(path) => self.status = format!("Saved {}", path.display()),
                FileEvent::Failed(e) => {
                    self.banner = Some(Banner {
                        ok: false,
                        title: "Saving failed".into(),
                        detail: e,
                    })
                }
            }
        }
    }

    // ---- actions ----------------------------------------------------------------

    fn copy_script(&mut self, ctx: &egui::Context) {
        let Ok(sql) = &self.script else { return };
        if self.clipboard.is_none() {
            self.clipboard = arboard::Clipboard::new().ok();
        }
        let copied = self
            .clipboard
            .as_mut()
            .is_some_and(|c| c.set_text(sql.clone()).is_ok());
        if !copied {
            // Fall back to the windowing system's clipboard via egui.
            ctx.copy_text(sql.clone());
        }
        self.status = "Script copied to clipboard".into();
    }

    fn save_script(&mut self, ctx: &egui::Context) {
        let (Ok(sql), Some(meta)) = (&self.script, &self.meta) else {
            return;
        };
        let sql = sql.clone();
        let file_name = format!("reorder_{}_{}.sql", meta.schema, meta.name).replace(
            |c: char| !(c.is_alphanumeric() || matches!(c, '_' | '-' | '.')),
            "_",
        );
        let tx = self.file_tx.clone();
        let ctx = ctx.clone();
        // The native dialog runs off the UI thread so the window keeps painting.
        self.runtime.spawn(async move {
            let picked = rfd::AsyncFileDialog::new()
                .set_title("Save migration script")
                .set_file_name(&file_name)
                .add_filter("SQL script", &["sql"])
                .save_file()
                .await;
            if let Some(handle) = picked {
                let path = handle.path().to_path_buf();
                let event = match tokio::fs::write(&path, sql).await {
                    Ok(()) => FileEvent::Saved(path),
                    Err(e) => FileEvent::Failed(format!("{}: {e}", path.display())),
                };
                let _ = tx.send(event);
                ctx.request_repaint();
            }
        });
    }

    fn start_dry_run(&mut self) {
        let Some(meta) = &self.meta else { return };
        match generate_migration(meta, &self.order, &self.options(Finish::Rollback)) {
            Ok(sql) => {
                self.banner = None;
                self.running = Some(ScriptKind::DryRun);
                self.status = "Dry run in progress…".into();
                self.db.send(DbCommand::RunScript {
                    kind: ScriptKind::DryRun,
                    sql,
                });
            }
            Err(e) => self.script = Err(e.to_string()),
        }
    }

    fn start_migration(&mut self) {
        let Ok(sql) = self.script.clone() else { return };
        self.banner = None;
        self.running = Some(ScriptKind::Migration);
        self.status = "Migration in progress…".into();
        self.db.send(DbCommand::RunScript {
            kind: ScriptKind::Migration,
            sql,
        });
    }

    // ---- panels -------------------------------------------------------------------

    /// Light / Dark / System buttons (laid out right-to-left by the caller).
    fn theme_selector(&mut self, ui: &mut Ui) {
        for choice in ThemeChoice::ALL.into_iter().rev() {
            let selected = self.persisted.theme == choice;
            let button = egui::Button::selectable(selected, choice.label());
            if ui.add(button).on_hover_text(choice.tooltip()).clicked() && !selected {
                self.persisted.theme = choice;
                ui.ctx().set_theme(choice.preference());
            }
        }
        ui.label(RichText::new("Theme:").weak());
    }

    fn connection_bar(&mut self, ui: &mut Ui) {
        let editable = matches!(self.conn, ConnState::Disconnected);
        let mut connect_requested = false;

        let mut save_requested = false;
        ui.horizontal_wrapped(|ui| {
            let default_name = SavedConnection::default_name(&self.persisted.connection);
            ui.label("Name");
            ui.add(
                TextEdit::singleline(&mut self.connection_name)
                    .hint_text(default_name)
                    .desired_width(130.0),
            )
            .on_hover_text("Name under which Save stores this connection");
            let p = &mut self.persisted.connection;
            ui.add_enabled_ui(editable, |ui| {
                ui.label("Host");
                ui.add(TextEdit::singleline(&mut p.host).desired_width(140.0));
                ui.label("Port");
                let mut port = p.port.to_string();
                if ui
                    .add(TextEdit::singleline(&mut port).desired_width(48.0))
                    .changed()
                {
                    if let Ok(v) = port.trim().parse() {
                        p.port = v;
                    } else if port.trim().is_empty() {
                        p.port = 0;
                    }
                }
                ui.label("Database");
                ui.add(TextEdit::singleline(&mut p.database).desired_width(110.0));
                ui.label("User");
                ui.add(TextEdit::singleline(&mut p.user).desired_width(100.0));
                ui.label("Password");
                let pw = ui.add(
                    TextEdit::singleline(&mut p.password)
                        .password(true)
                        .desired_width(110.0),
                );
                if pw.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    connect_requested = true;
                }
                ui.label("SSL");
                egui::ComboBox::from_id_salt("ssl-mode")
                    .selected_text(p.ssl_mode.label())
                    .width(100.0)
                    .show_ui(ui, |ui| {
                        for mode in SslMode::ALL {
                            ui.selectable_value(&mut p.ssl_mode, mode, mode.label())
                                .on_hover_text(mode.description());
                        }
                    })
                    .response
                    .on_hover_text(p.ssl_mode.description());
            });

            ui.separator();
            ui.checkbox(&mut self.save_password, "Save password").on_hover_text(
                "Store the password in the connections file (plain text, readable only by you).",
            );
            let save_label = if self.active_connection.is_some() {
                "💾 Update"
            } else {
                "💾 Save"
            };
            if ui
                .add_enabled(
                    self.store.load_error().is_none(),
                    egui::Button::new(save_label),
                )
                .on_hover_text(format!(
                    "Save this connection to {}",
                    self.store.path().display()
                ))
                .on_disabled_hover_text("The connections file has errors; fix it first.")
                .clicked()
            {
                save_requested = true;
            }
            ui.separator();
            match &self.conn {
                ConnState::Disconnected => {
                    if ui.button("🔌 Connect").clicked() {
                        connect_requested = true;
                    }
                }
                ConnState::Connecting => {
                    ui.add_enabled(false, egui::Button::new("Connecting…"));
                    ui.spinner();
                }
                ConnState::Connected(_) => {
                    if ui
                        .add_enabled(self.running.is_none(), egui::Button::new("Disconnect"))
                        .clicked()
                    {
                        self.db.send(DbCommand::Disconnect);
                    }
                }
            }

            let (color, text) = match &self.conn {
                ConnState::Disconnected => (Color32::GRAY, "Disconnected".to_owned()),
                ConnState::Connecting => {
                    (Color32::from_rgb(0xe0, 0xa0, 0x20), "Connecting".to_owned())
                }
                ConnState::Connected(i) => (
                    Color32::from_rgb(0x40, 0xc0, 0x60),
                    format!(
                        "{}@{} · PostgreSQL {}{}",
                        i.user,
                        i.database,
                        i.version.split_whitespace().next().unwrap_or(&i.version),
                        if i.tls { " · TLS" } else { "" }
                    ),
                ),
            };
            let (rect, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
            ui.painter().circle_filled(rect.center(), 5.0, color);
            ui.label(text);
        });

        if let Some(err) = &self.conn_error {
            ui.horizontal(|ui| {
                ui.label(RichText::new("⛔").color(Color32::from_rgb(0xe0, 0x50, 0x50)));
                ui.add(
                    egui::Label::new(RichText::new(err).color(Color32::from_rgb(0xe0, 0x60, 0x60)))
                        .wrap(),
                );
            });
        }

        if save_requested {
            self.save_connection();
        }
        if connect_requested && editable {
            self.request_connect();
        }
    }

    fn connections_section(&mut self, ui: &mut Ui) {
        let mut action = None;
        ui.horizontal(|ui| {
            ui.heading("Connections");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let editable = matches!(self.conn, ConnState::Disconnected);
                if ui
                    .add_enabled(editable, egui::Button::new("+ New").small())
                    .on_hover_text("Clear the connection bar to enter a new connection")
                    .on_disabled_hover_text("Disconnect first")
                    .clicked()
                {
                    action = Some(ConnectionAction::New);
                }
            });
        });

        if let Some(e) = self.store.load_error() {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("⛔ {e}")).color(Color32::from_rgb(0xe0, 0x60, 0x60)),
                )
                .wrap(),
            );
        } else if self.store.connections().is_empty() {
            ui.label(
                RichText::new("No saved connections yet. Fill in the bar above and click Save.")
                    .weak(),
            );
        }

        let busy = self.running.is_some();
        let connected_name = match &self.conn {
            ConnState::Connected(_) | ConnState::Connecting => self.active_connection.clone(),
            ConnState::Disconnected => None,
        };
        let connecting = matches!(self.conn, ConnState::Connecting);
        let visuals = ui.visuals().clone();
        ScrollArea::vertical()
            .id_salt("saved-connections")
            .max_height(220.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                for c in self.store.connections() {
                    let is_active = self
                        .active_connection
                        .as_deref()
                        .is_some_and(|a| a.eq_ignore_ascii_case(&c.name));
                    let is_live = is_active
                        && connected_name
                            .as_deref()
                            .is_some_and(|n| n.eq_ignore_ascii_case(&c.name));
                    ui.horizontal(|ui| {
                        let color = match (is_live, connecting) {
                            (true, true) => Color32::from_rgb(0xe0, 0xa0, 0x20),
                            (true, false) => Color32::from_rgb(0x40, 0xc0, 0x60),
                            _ => visuals.weak_text_color().gamma_multiply(0.4),
                        };
                        let (rect, _) =
                            ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                        ui.painter().circle_filled(rect.center(), 4.0, color);

                        let mut job = LayoutJob::default();
                        job.append(
                            &c.name,
                            0.0,
                            egui::TextFormat::simple(
                                FontId::proportional(14.0),
                                visuals.text_color(),
                            ),
                        );
                        job.append(
                            &format!("\n{}", c.summary()),
                            0.0,
                            egui::TextFormat::simple(
                                FontId::proportional(11.0),
                                if is_active {
                                    visuals.text_color().gamma_multiply(0.8)
                                } else {
                                    visuals.weak_text_color()
                                },
                            ),
                        );
                        let response = ui
                            .add_enabled(
                                !busy,
                                egui::Button::selectable(is_active, job)
                                    // A growing spacer before the right text keeps the
                                    // name left-aligned in the full-width button.
                                    .right_text(if c.password.is_some() { "🔑" } else { "" })
                                    .min_size(egui::vec2(ui.available_width(), 0.0)),
                            )
                            .on_hover_text(format!(
                                "Click to connect\nSSL: {}{}",
                                c.ssl_mode.label(),
                                if c.password.is_some() {
                                    " · password saved"
                                } else {
                                    ""
                                }
                            ));
                        if response.clicked() {
                            action = Some(ConnectionAction::Connect(c.name.clone()));
                        }
                        response.context_menu(|ui| {
                            if ui
                                .add_enabled(!busy, egui::Button::new("Connect"))
                                .clicked()
                            {
                                action = Some(ConnectionAction::Connect(c.name.clone()));
                            }
                            let editable = !is_live;
                            if ui
                                .add_enabled(editable, egui::Button::new("Edit"))
                                .on_hover_text("Load into the connection bar, change, then Update")
                                .clicked()
                            {
                                action = Some(ConnectionAction::Load(c.name.clone()));
                            }
                            if ui
                                .add_enabled(editable, egui::Button::new("Duplicate"))
                                .clicked()
                            {
                                action = Some(ConnectionAction::Duplicate(c.name.clone()));
                            }
                            ui.separator();
                            if ui.button("Delete…").clicked() {
                                action = Some(ConnectionAction::AskDelete(c.name.clone()));
                            }
                        });
                    });
                }
            });
        if let Some(a) = action {
            self.apply_connection_action(a);
        }
    }

    fn delete_dialog(&mut self, ctx: &egui::Context) {
        let Some(name) = self.delete_request.clone() else {
            return;
        };
        let mut close = false;
        let response = egui::Modal::new(Id::unique("delete-connection")).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading("Delete saved connection?");
            ui.add_space(6.0);
            ui.label(format!(
                "\"{name}\" will be removed from {}. The database itself is not affected.",
                self.store.path().display()
            ));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Cancel").clicked() {
                    close = true;
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("Delete").clicked() {
                        match self.store.remove(&name) {
                            Ok(_) => {
                                self.status = format!("Deleted saved connection \"{name}\"");
                                if self
                                    .active_connection
                                    .as_deref()
                                    .is_some_and(|a| a.eq_ignore_ascii_case(&name))
                                {
                                    self.active_connection = None;
                                    self.persisted.last_connection = None;
                                }
                            }
                            Err(e) => self.conn_error = Some(format!("Could not delete: {e}")),
                        }
                        close = true;
                    }
                });
            });
        });
        if close || response.should_close() {
            self.delete_request = None;
        }
    }

    fn table_sidebar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.heading("Tables");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let can = self.connected().is_some() && !self.tables_loading;
                if ui
                    .add_enabled(can, egui::Button::new("⟳").small())
                    .on_hover_text("Reload table list")
                    .clicked()
                {
                    self.reload_tables();
                }
                if self.tables_loading {
                    ui.spinner();
                }
            });
        });
        ui.add(
            TextEdit::singleline(&mut self.table_filter)
                .hint_text("🔍 Filter tables")
                .desired_width(f32::INFINITY),
        );
        ui.add_space(4.0);

        if self.connected().is_none() {
            ui.label(RichText::new("Connect to list tables.").weak());
            return;
        }

        let filter = self.table_filter.to_lowercase();
        let mut clicked = None;
        ScrollArea::vertical()
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                let mut i = 0;
                while i < self.tables.len() {
                    let schema = self.tables[i].schema.clone();
                    let group: Vec<&TableSummary> = self.tables[i..]
                        .iter()
                        .take_while(|t| t.schema == schema)
                        .collect();
                    i += group.len();
                    let visible: Vec<_> = group
                        .into_iter()
                        .filter(|t| {
                            filter.is_empty()
                                || format!("{}.{}", t.schema, t.name)
                                    .to_lowercase()
                                    .contains(&filter)
                        })
                        .collect();
                    if visible.is_empty() {
                        continue;
                    }
                    egui::CollapsingHeader::new(format!("{schema}  ({})", visible.len()))
                        .id_salt(("schema", &schema))
                        .default_open(true)
                        .show(ui, |ui| {
                            for t in visible {
                                let selected = self.selected.as_ref() == Some(t);
                                if ui.selectable_label(selected, &t.name).clicked() && !selected {
                                    clicked = Some(t.clone());
                                }
                            }
                        });
                }
                if self.tables.is_empty() && !self.tables_loading {
                    ui.label(RichText::new("No tables found.").weak());
                }
            });
        if let Some(t) = clicked {
            self.select_table(t);
        }
    }

    fn center(&mut self, ui: &mut Ui) {
        if self.connected().is_none() && self.meta.is_none() {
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
                Color32::from_rgb(0x40, 0xb0, 0x60)
            } else if new.padding_bytes > now.padding_bytes {
                Color32::from_rgb(0xe0, 0xa0, 0x20)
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
            self.regenerate();
        }
    }

    fn migration_panel(&mut self, ui: &mut Ui) {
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
                .checkbox(&mut self.persisted.verify_row_count, "Verify row count after copy")
                .on_hover_text("Adds a check that aborts the transaction unless the new table holds exactly as many rows as the old one.")
                .changed()
            {
                self.regenerate();
            }
        });

        let has_script = self.script.is_ok();
        let connected = self.connected().is_some();
        let idle = self.running.is_none();
        let ctx = ui.ctx().clone();
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(has_script, egui::Button::new("📋 Copy")).clicked() {
                self.copy_script(&ctx);
            }
            if ui.add_enabled(has_script, egui::Button::new("💾 Save .sql…")).clicked() {
                self.save_script(&ctx);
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
                self.start_dry_run();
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
                    self.db.cancel_running_query();
                }
            });
        }

        let mut close_banner = false;
        if let Some(b) = &self.banner {
            let (fill, stroke) = if b.ok {
                (
                    Color32::from_rgb(0x20, 0x60, 0x30).gamma_multiply(0.35),
                    Color32::from_rgb(0x40, 0xb0, 0x60),
                )
            } else {
                (
                    Color32::from_rgb(0x70, 0x20, 0x20).gamma_multiply(0.35),
                    Color32::from_rgb(0xe0, 0x50, 0x50),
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

    fn confirm_dialog(&mut self, ctx: &egui::Context) {
        // Direct field access (not `self.connected()`) keeps the borrows disjoint.
        let info = match &self.conn {
            ConnState::Connected(info) => Some(info),
            _ => None,
        };
        let (Some(confirm), Some(meta), Some(info)) = (&mut self.confirm, &self.meta, info) else {
            self.confirm = None;
            return;
        };
        let p = &self.persisted.connection;
        let mut execute = false;
        let mut cancel = false;

        let response = egui::Modal::new(Id::unique("confirm-migration")).show(ctx, |ui| {
            ui.set_width(520.0);
            ui.heading("⚠ Execute migration?");
            ui.add_space(6.0);
            ui.label(format!(
                "This rebuilds {}.{} on database \"{}\" at {}:{} as \"{}\". The table and its \
                 dependent views are dropped and recreated in one transaction; reads and writes are \
                 blocked until it commits. A temporary table {} is used.",
                meta.schema, meta.name, info.database, p.host, p.port, info.user, new_table_name(meta)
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
            self.start_migration();
        } else if cancel {
            self.confirm = None;
        }
    }
}

#[cfg(debug_assertions)]
impl ReorderApp {
    /// Drive `devtools::DevScript`: wait until idle, run the actions, settle,
    /// screenshot, close.
    fn run_dev_script(&mut self, ctx: &egui::Context) {
        use super::devtools::Action;
        // Idle: nothing in flight, and a selected table (if any) has loaded.
        let idle = !matches!(self.conn, ConnState::Connecting)
            && (self.connected().is_none() || self.selected.is_none() || self.meta.is_some())
            && !self.table_loading
            && !self.tables_loading
            && self.running.is_none();
        let Some(dev) = &mut self.dev else { return };
        ctx.request_repaint();
        if dev.is_done() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if !idle || dev.shot_requested {
            return;
        }
        if let Some(action) = dev.actions.get(dev.next_action) {
            dev.next_action += 1;
            dev.settle_frames = 0;
            match action {
                Action::Optimize => {
                    if let Some(meta) = &self.meta {
                        self.order = optimized_order(meta, &self.order);
                        self.regenerate();
                    }
                }
                Action::Reverse => {
                    self.order.reverse();
                    self.regenerate();
                }
                Action::DryRun => self.start_dry_run(),
                Action::Confirm => self.confirm = Some(Confirm::default()),
                Action::AskDelete => {
                    self.delete_request = self.store.connections().first().map(|c| c.name.clone());
                }
                Action::Light | Action::Dark => {
                    let theme = if matches!(action, Action::Light) {
                        ThemeChoice::Light
                    } else {
                        ThemeChoice::Dark
                    };
                    self.persisted.theme = theme;
                    ctx.set_theme(theme.preference());
                }
            }
            return;
        }
        dev.settle_frames += 1;
        if dev.settle_frames > 10 {
            dev.shot_requested = true;
            ctx.send_viewport_cmd(dev.screenshot_command());
        }
    }
}

fn fmt_duration(d: Duration) -> String {
    if d.as_secs() >= 60 {
        format!("{}m {:.1}s", d.as_secs() / 60, (d.as_secs_f64() % 60.0))
    } else if d.as_millis() >= 1000 {
        format!("{:.2}s", d.as_secs_f64())
    } else {
        format!("{} ms", d.as_millis())
    }
}

fn error_frame(ui: &mut Ui, title: &str, detail: &str) {
    Frame::new()
        .fill(Color32::from_rgb(0x70, 0x20, 0x20).gamma_multiply(0.3))
        .stroke(Stroke::new(1.0, Color32::from_rgb(0xe0, 0x50, 0x50)))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::same(8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(format!("⛔ {title}")).strong());
            ui.add(
                egui::Label::new(RichText::new(detail).monospace())
                    .selectable(true)
                    .wrap(),
            );
        });
}

fn warning_row(ui: &mut Ui, w: &SafetyWarning) {
    let (label, color) = match w.severity {
        Severity::Danger => ("DANGER", Color32::from_rgb(0xe0, 0x50, 0x50)),
        Severity::Warning => ("WARNING", Color32::from_rgb(0xe0, 0xa0, 0x20)),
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
                ui.label(RichText::new(label).small().strong().color(color));
                ui.add(egui::Label::new(&w.message).wrap());
            });
        });
    ui.add_space(2.0);
}

impl eframe::App for ReorderApp {
    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_events();
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        egui::Panel::top("connection")
            .frame(Frame::side_top_panel(ui.style()).inner_margin(Margin::symmetric(8, 6)))
            .show(ui, |ui| self.connection_bar(ui));

        egui::Panel::bottom("status")
            .frame(Frame::side_top_panel(ui.style()).inner_margin(Margin::symmetric(8, 3)))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&self.status).small());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(concat!(
                                "pg-column-reorder v",
                                env!("CARGO_PKG_VERSION")
                            ))
                            .small()
                            .weak(),
                        );
                        ui.separator();
                        self.theme_selector(ui);
                    });
                });
            });

        egui::Panel::left("tables")
            .resizable(true)
            .default_size(280.0)
            .size_range(180.0..=500.0)
            .show(ui, |ui| {
                self.connections_section(ui);
                ui.separator();
                self.table_sidebar(ui);
            });

        egui::Panel::right("migration")
            .resizable(true)
            .default_size(640.0)
            .size_range(360.0..=1400.0)
            .show(ui, |ui| self.migration_panel(ui));

        egui::CentralPanel::default().show(ui, |ui| self.center(ui));

        self.confirm_dialog(&ctx);
        self.delete_dialog(&ctx);

        #[cfg(debug_assertions)]
        self.run_dev_script(&ctx);

        // Keep spinners animating while background work is pending.
        if self.running.is_some()
            || self.table_loading
            || self.tables_loading
            || matches!(self.conn, ConnState::Connecting)
        {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, eframe::APP_KEY, &self.persisted);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn libpq_environment_prefills_connection() {
        let o = StartupOptions::parse(
            Vec::new(),
            env(&[
                ("PGHOST", "db.example"),
                ("PGPORT", "6543"),
                ("PGSSLMODE", "verify-full"),
            ]),
        )
        .unwrap();
        let mut p = ConnectionParams::default();
        o.apply(&mut p);
        assert_eq!(p.host, "db.example");
        assert_eq!(p.port, 6543);
        assert_eq!(p.ssl_mode, SslMode::VerifyFull);
        assert_eq!(p.user, "postgres", "unset variables keep the saved value");
        assert!(!o.connect);
    }

    #[test]
    fn table_flag_implies_connect() {
        let args = ["--table", "sales.orders"].map(String::from);
        let o = StartupOptions::parse(args, env(&[])).unwrap();
        assert!(o.connect);
        assert_eq!(
            o.table,
            Some(TableSummary {
                schema: "sales".into(),
                name: "orders".into()
            })
        );

        let o = StartupOptions::parse(["--table".into(), "users".into()], env(&[])).unwrap();
        assert_eq!(o.table.unwrap().schema, "public");
    }

    #[test]
    fn saved_connection_flags() {
        let args = ["--connection", "Staging", "--connections", "/tmp/c.toml"].map(String::from);
        let o = StartupOptions::parse(args, env(&[])).unwrap();
        assert_eq!(o.connection.as_deref(), Some("Staging"));
        assert!(o.connect, "--connection implies connecting");
        assert_eq!(o.connections_file, Some(PathBuf::from("/tmp/c.toml")));
        assert!(StartupOptions::parse(["--connection".into()], env(&[])).is_err());
    }

    #[test]
    fn bad_arguments_are_rejected() {
        assert!(StartupOptions::parse(["--nope".into()], env(&[])).is_err());
        assert!(StartupOptions::parse(["--table".into()], env(&[])).is_err());
        assert_eq!(
            StartupOptions::parse(["--help".into()], env(&[])),
            Err(String::new())
        );
    }
}
