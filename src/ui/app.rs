//! `eframe::App` implementation: the workspace shell.
//!
//! The shell owns the connection bar, the sidebar (saved connections, tools
//! and saved queries, tables), the tab strip and the status bar, and routes
//! database events to the tabs (see `ui::tabs`).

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

use super::tabs::{
    AMBER, AppContext, CascadeDeleteTab, ColumnReorderTab, ConnectionChange, FileEvent,
    KeyRemapTab, QueryDashboardTab, RED, ShellRequest, TabBadge, TabId, ToolKind, ToolTab, chip,
    downcast,
};
use crate::config::{ConnectionStore, SaveOutcome, SavedConnection};
use crate::db::{self, ConnectionParams, DbCommand, DbEvent, ServerInfo, SslMode};
use crate::model::TableSummary;
use crate::sql::ident::qualified;
use crate::storage::queries::{QueryStore, QueryStoreChange, SavedQuery};

/// Settings remembered between runs (never the password).
#[derive(Serialize, Deserialize)]
#[serde(default)]
struct Persisted {
    connection: ConnectionParams,
    verify_row_count: bool,
    /// Name of the saved connection used last.
    last_connection: Option<String>,
    theme: ThemeChoice,
    /// Whether the Column Reorderer tab was open.
    reorder_open: bool,
    /// Saved queries open as tabs, reopened on start.
    open_queries: Vec<String>,
    /// Reopen the session when the server closes it (idle timeouts).
    auto_reconnect: bool,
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
            reorder_open: true,
            open_queries: Vec::new(),
            auto_reconnect: true,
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
    /// Open this saved query on start (`--query NAME`).
    pub query: Option<String>,
    /// Saved queries file location (`--queries FILE`).
    pub queries_file: Option<PathBuf>,
}

/// Why a tab can't be closed right now.
const BUSY_TAB: &str =
    "A migration or purge is running in this tab; it can close once that finishes.";

pub const USAGE: &str = "\
Usage: pg-workbench [OPTIONS]

  --connection NAME      connect with the saved connection NAME
  --connect              connect on startup with the last used / environment settings
  --table SCHEMA.TABLE   open this table once connected (implies --connect;
                         a name without a schema means public)
  --connections FILE     saved connections file (default: $PG_REORDER_CONNECTIONS,
                         else <config dir>/pg-workbench/connections.toml)
  --query NAME           open the saved query NAME in a dashboard tab
  --queries FILE         saved queries file (default: $PG_REORDER_QUERIES,
                         else <config dir>/pg-workbench/queries.toml)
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
                "--query" => {
                    o.query = Some(args.next().ok_or("--query needs a name")?);
                }
                "--queries" => {
                    let file = args.next().ok_or("--queries needs a file path")?;
                    o.queries_file = Some(PathBuf::from(file));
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

/// A pending dialog about a saved query.
enum QueryDialog {
    Rename {
        old: String,
        name: String,
        error: Option<String>,
    },
    Delete(String),
}

pub struct WorkbenchApp {
    app: AppContext,
    events: mpsc::UnboundedReceiver<DbEvent>,
    file_rx: mpsc::UnboundedReceiver<FileEvent>,

    persisted: Persisted,
    conn: ConnState,
    conn_error: Option<String>,
    /// Why the server closed the main session; it reopens on next use.
    session_closed: Option<String>,
    /// The closed main session is being reopened.
    reopening: bool,

    store: ConnectionStore,
    /// Saved connection currently loaded in the connection bar.
    active_connection: Option<String>,
    /// "Name" field of the connection bar.
    connection_name: String,
    save_password: bool,
    /// Saved connection awaiting delete confirmation.
    delete_request: Option<String>,
    /// Target of the most recent connect request; switching to another
    /// database clears everything tied to the old one.
    last_target: Option<(String, u16, String, String)>,

    tables_loading: bool,
    table_filter: String,

    tabs: Vec<Box<dyn ToolTab>>,
    active_tab: Option<TabId>,
    query_filter: String,
    query_dialog: Option<QueryDialog>,
    /// Tab with unsaved changes awaiting "discard?" confirmation.
    /// Tabs with unsaved changes waiting for a "discard?" answer, in order.
    close_queue: Vec<TabId>,
    #[cfg(debug_assertions)]
    dev: Option<super::devtools::DevScript>,
}

impl WorkbenchApp {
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

        let queries_path = startup
            .queries_file
            .clone()
            .or_else(QueryStore::default_path)
            .unwrap_or_else(|| PathBuf::from(crate::storage::queries::FILE_NAME));
        let (queries, query_warnings) = QueryStore::load(queries_path);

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
        db.set_auto_reconnect(persisted.auto_reconnect);
        let (file_tx, file_rx) = mpsc::unbounded_channel();
        let mut app = AppContext::new(runtime, db, queries, file_tx);
        app.verify_row_count = persisted.verify_row_count;
        if let Some(e) = app.queries.load_error() {
            app.toasts
                .error("Saved queries not loaded; see the sidebar");
            app.status = format!("Saved queries not loaded: {e}");
        } else if !query_warnings.is_empty() {
            app.status = format!("Saved queries: {}", query_warnings.join("; "));
        }

        let mut shell = Self {
            app,
            events,
            file_rx,
            persisted,
            conn: ConnState::Disconnected,
            conn_error,
            session_closed: None,
            reopening: false,
            connection_name: active_connection.clone().unwrap_or_default(),
            active_connection,
            save_password,
            delete_request: None,
            last_target: None,
            store,
            tables_loading: false,
            table_filter: String::new(),
            tabs: Vec::new(),
            active_tab: None,
            query_filter: String::new(),
            query_dialog: None,
            close_queue: Vec::new(),
            #[cfg(debug_assertions)]
            dev: super::devtools::DevScript::from_env(),
        };

        // Reopen the workspace: the reorderer (unless closed last time or a
        // table was requested), then the saved queries that were open.
        if shell.persisted.reorder_open || startup.table.is_some() {
            shell.open_tool(ToolKind::ColumnReorder);
        }
        for name in shell.persisted.open_queries.clone() {
            shell.open_saved_query(&name, true);
        }
        // Opened once the connection is up (see `ConnectionChange::Connected`).
        if let Some(table) = startup.table {
            let reorder = shell.open_tool(ToolKind::ColumnReorder);
            if let Some(t) = shell
                .tab_mut(reorder)
                .and_then(downcast::<ColumnReorderTab>)
            {
                t.preselect(table);
            }
        } else if let Some(first) = shell.tabs.first() {
            shell.active_tab = Some(first.id());
        }
        if let Some(name) = &startup.query
            && !shell.open_saved_query(name, false)
        {
            shell.app.status = format!("No saved query named \"{name}\"");
        }
        if connect {
            shell.request_connect();
        }
        shell
    }

    // ---- connection -------------------------------------------------------------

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
            self.app.endpoint = format!("{}:{}", p.host, p.port);
            self.app.status = format!("Connecting to {}:{}…", p.host, p.port);
            self.app.db.send(DbCommand::Connect(p));
        }
    }

    /// Forget everything that belongs to the previous database.
    fn reset_database_state(&mut self) {
        self.app.tables.clear();
        self.broadcast(ConnectionChange::TargetChanged);
    }

    fn broadcast(&mut self, change: ConnectionChange) {
        for tab in &mut self.tabs {
            tab.on_connection(change, &mut self.app);
        }
    }

    /// A tab is using the main session (e.g. a running migration).
    fn session_busy(&self) -> bool {
        self.tabs.iter().any(|t| t.holds_session())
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
                self.app.status = format!(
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
                    self.app.status = "Change the database or user, then Save the copy.".into();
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

    fn reload_tables(&mut self) {
        self.tables_loading = true;
        self.app.db.send(DbCommand::ListTables);
    }

    // ---- tabs -------------------------------------------------------------------------

    fn tab_mut(&mut self, id: TabId) -> Option<&mut Box<dyn ToolTab>> {
        self.tabs.iter_mut().find(|t| t.id() == id)
    }

    fn reorder_tab(&mut self) -> Option<&mut ColumnReorderTab> {
        self.tabs.iter_mut().find_map(downcast::<ColumnReorderTab>)
    }

    /// Open (or focus, for single-instance tools) a tool; returns its tab id.
    fn open_tool(&mut self, kind: ToolKind) -> TabId {
        if kind.single_instance() {
            let existing = self
                .tabs
                .iter()
                .find(|t| t.tool_kind() == Some(kind))
                .map(|t| t.id());
            if let Some(id) = existing {
                self.active_tab = Some(id);
                return id;
            }
        }
        let id = self.app.next_id();
        let mut tab = kind.open(id);
        if self.app.connected().is_some() {
            tab.on_connection(ConnectionChange::Connected, &mut self.app);
        }
        // Tools go before query tabs, in launcher order.
        let at = self
            .tabs
            .iter()
            .position(|t| t.badge() != TabBadge::Tool)
            .unwrap_or(self.tabs.len());
        self.tabs.insert(at, tab);
        self.active_tab = Some(id);
        id
    }

    /// Open a saved query; focuses an existing tab for it unless `new_tab`.
    fn open_saved_query(&mut self, name: &str, new_tab: bool) -> bool {
        let Some(query) = self.app.queries.find(name).cloned() else {
            return false;
        };
        if !new_tab
            && let Some(id) = self
                .tabs
                .iter_mut()
                .filter_map(|t| {
                    let id = t.id();
                    downcast::<QueryDashboardTab>(t)
                        .and_then(|q| q.saved_name().map(str::to_owned))
                        .filter(|n| n.eq_ignore_ascii_case(&query.name))
                        .map(|_| id)
                })
                .next()
        {
            self.active_tab = Some(id);
            return true;
        }
        let id = self.app.next_id();
        self.tabs
            .push(Box::new(QueryDashboardTab::from_saved(id, query)));
        self.active_tab = Some(id);
        true
    }

    fn new_query(&mut self, name: Option<String>, sql: String) {
        let base = name.unwrap_or_else(|| "New query".into());
        let name = self.app.queries.free_name(&base);
        let id = self.app.next_id();
        self.tabs
            .push(Box::new(QueryDashboardTab::new_draft(id, name, sql)));
        self.active_tab = Some(id);
    }

    /// Close tabs: clean ones at once, ones with unsaved changes after
    /// asking. Tabs running a migration or purge stay open.
    fn request_close(&mut self, ids: &[TabId]) {
        let mut kept = 0;
        for &id in ids {
            match self.tabs.iter().find(|t| t.id() == id) {
                Some(t) if !t.closable() => {}
                Some(t) if t.holds_session() => kept += 1,
                Some(t) if t.dirty() => {
                    if !self.close_queue.contains(&id) {
                        self.close_queue.push(id);
                    }
                }
                Some(_) => self.close_tab(id),
                None => {}
            }
        }
        if kept > 0 {
            self.app.status =
                format!("{kept} tab(s) left open: a migration or purge is still running in them");
        }
    }

    fn close_tab(&mut self, id: TabId) {
        let Some(pos) = self.tabs.iter().position(|t| t.id() == id) else {
            return;
        };
        let mut tab = self.tabs.remove(pos);
        tab.on_close(&mut self.app);
        if self.active_tab == Some(id) {
            self.active_tab = self
                .tabs
                .get(pos)
                .or_else(|| self.tabs.get(pos.wrapping_sub(1)))
                .or_else(|| self.tabs.last())
                .map(|t| t.id());
        }
    }

    fn open_table_in_reorderer(&mut self, table: TableSummary) {
        self.open_tool(ToolKind::ColumnReorder);
        let Self { tabs, app, .. } = self;
        if let Some(t) = tabs.iter_mut().find_map(downcast::<ColumnReorderTab>) {
            t.select_table(table, app);
        }
    }

    /// Open a new cascade-delete tab with `table` as its root table.
    fn open_cascade_delete(&mut self, table: TableSummary) {
        let id = self.open_tool(ToolKind::CascadeDelete);
        if let Some(t) = self.tab_mut(id).and_then(downcast::<CascadeDeleteTab>) {
            t.preselect(table);
        }
    }

    /// Open a new key-remap tab on `table`.
    fn open_key_remap(&mut self, table: TableSummary) {
        let id = self.open_tool(ToolKind::KeyRemap);
        let Self { tabs, app, .. } = self;
        if let Some(t) = tabs
            .iter_mut()
            .find(|t| t.id() == id)
            .and_then(downcast::<KeyRemapTab>)
        {
            t.preselect(table, app);
        }
    }

    fn new_query_for_table(&mut self, table: &TableSummary) {
        let sql = format!(
            "SELECT *\nFROM {}\nLIMIT {{{{limit_rows:int=100}}}}",
            qualified(&table.schema, &table.name)
        );
        self.new_query(Some(format!("{}.{}", table.schema, table.name)), sql);
    }

    fn queries_changed(&mut self, change: QueryStoreChange) {
        for tab in &mut self.tabs {
            tab.on_queries_changed(&change, &mut self.app);
        }
    }

    // ---- events -----------------------------------------------------------------------

    fn handle_events(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            match event {
                DbEvent::Connected(info) => {
                    self.app.status = format!(
                        "Connected to {} as {} (PostgreSQL {})",
                        info.database, info.user, info.version
                    );
                    self.app.server = Some(info.clone());
                    self.conn = ConnState::Connected(info);
                    self.conn_error = None;
                    self.session_closed = None;
                    self.reopening = false;
                    self.reload_tables();
                    self.broadcast(ConnectionChange::Connected);
                }
                DbEvent::ConnectFailed(e) => {
                    self.conn = ConnState::Disconnected;
                    self.app.server = None;
                    self.app.status = "Connection failed".into();
                    self.conn_error = Some(e);
                }
                DbEvent::SessionClosed(reason) => {
                    // Still "connected": the worker reopens the session when
                    // something needs it, so the server's idle policy holds.
                    self.app.status =
                        "The server closed the idle session; it reopens on next use".into();
                    self.session_closed = Some(reason);
                }
                DbEvent::Reconnecting => {
                    self.reopening = true;
                    self.app.status = "Reconnecting…".into();
                }
                DbEvent::Reconnected(info) => {
                    self.app.status = format!("Reconnected to {} as {}", info.database, info.user);
                    self.app.toasts.info("Session reopened");
                    self.app.server = Some(info.clone());
                    self.conn = ConnState::Connected(info);
                    self.session_closed = None;
                    self.reopening = false;
                }
                DbEvent::Disconnected(reason) => {
                    self.conn = ConnState::Disconnected;
                    self.session_closed = None;
                    self.reopening = false;
                    self.app.server = None;
                    self.tables_loading = false;
                    self.app.status = "Disconnected".into();
                    if let Some(r) = reason {
                        self.conn_error = Some(format!("Connection lost: {r}"));
                    }
                    self.broadcast(ConnectionChange::Disconnected);
                }
                DbEvent::Tables(result) => {
                    self.tables_loading = false;
                    match result {
                        Ok(t) => {
                            self.app.status = format!("{} tables", t.len());
                            self.app.tables = t;
                        }
                        Err(e) => self.conn_error = Some(format!("Listing tables failed: {e}")),
                    }
                }
                other => {
                    // Tab-specific: offered to each tab until one takes it.
                    // Unclaimed events (e.g. for a closed tab) are dropped.
                    let mut event = Some(other);
                    for tab in &mut self.tabs {
                        tab.on_db_event(&mut event, &mut self.app);
                        if event.is_none() {
                            break;
                        }
                    }
                }
            }
        }

        while let Ok(event) = self.file_rx.try_recv() {
            match event {
                FileEvent::Saved(path) => {
                    self.app.status = format!("Saved {}", path.display());
                    self.app.toasts.success(format!("Saved {}", path.display()));
                }
                FileEvent::Failed(e) => {
                    self.app.status = format!("Saving failed: {e}");
                    self.app.toasts.error(format!("Saving failed: {e}"));
                }
            }
        }
    }

    fn handle_requests(&mut self) {
        for request in std::mem::take(&mut self.app.requests) {
            match request {
                ShellRequest::QueriesChanged(change) => self.queries_changed(change),
            }
        }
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
                        .add_enabled(!self.session_busy(), egui::Button::new("Disconnect"))
                        .clicked()
                    {
                        self.app.db.send(DbCommand::Disconnect);
                    }
                }
            }
            if ui
                .checkbox(&mut self.persisted.auto_reconnect, "Auto-reconnect")
                .on_hover_text(
                    "When the server closes the session (for example idle_session_timeout), \
                     reopen it automatically the next time it is needed. \
                     Off: a closed session disconnects.",
                )
                .changed()
            {
                self.app
                    .db
                    .set_auto_reconnect(self.persisted.auto_reconnect);
            }

            let (color, text) = match &self.conn {
                ConnState::Disconnected => (Color32::GRAY, "Disconnected".to_owned()),
                ConnState::Connecting => {
                    (Color32::from_rgb(0xe0, 0xa0, 0x20), "Connecting".to_owned())
                }
                ConnState::Connected(i) => (
                    if self.session_closed.is_some() || self.reopening {
                        Color32::from_rgb(0xe0, 0xa0, 0x20)
                    } else {
                        Color32::from_rgb(0x40, 0xc0, 0x60)
                    },
                    format!(
                        "{}@{} · PostgreSQL {}{}{}",
                        i.user,
                        i.database,
                        i.version.split_whitespace().next().unwrap_or(&i.version),
                        if i.tls { " · TLS" } else { "" },
                        if self.reopening {
                            " · reconnecting…"
                        } else if self.session_closed.is_some() {
                            " · idle, reopens on use"
                        } else {
                            ""
                        }
                    ),
                ),
            };
            let (rect, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
            ui.painter().circle_filled(rect.center(), 5.0, color);
            let label = ui.label(text);
            if let Some(reason) = &self.session_closed {
                label.on_hover_text(format!(
                    "The server closed the session:\n{reason}\n\nIt is reopened automatically \
                     the next time the app needs it."
                ));
            }
            if self.reopening {
                ui.spinner();
            }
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

        let busy = self.session_busy();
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
                                self.app.status = format!("Deleted saved connection \"{name}\"");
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

    /// Tools launcher + saved queries.
    fn library_section(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.heading("Tools & Queries");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add(egui::Button::new("+ New query").small())
                    .on_hover_text("Open a new query dashboard with an empty editor")
                    .clicked()
                {
                    self.new_query(None, String::new());
                }
            });
        });

        let active = self.active_tab;
        let mut open_tool = None;
        for kind in ToolKind::ALL {
            let is_active = self
                .tabs
                .iter()
                .any(|t| Some(t.id()) == active && t.tool_kind() == Some(kind));
            if ui
                .selectable_label(is_active, format!("{}  {}", kind.icon(), kind.title()))
                .on_hover_text(kind.description())
                .clicked()
            {
                open_tool = Some(kind);
            }
        }
        if let Some(kind) = open_tool {
            self.open_tool(kind);
        }

        if let Some(e) = self.app.queries.load_error() {
            ui.add(
                egui::Label::new(RichText::new(format!("⛔ Saved queries: {e}")).color(RED)).wrap(),
            );
            return;
        }
        if self.app.queries.queries().is_empty() {
            ui.label(
                RichText::new("No saved queries yet. Click \"+ New query\", then Save.")
                    .weak()
                    .small(),
            );
            return;
        }
        if self.app.queries.queries().len() > 6 {
            ui.add(
                TextEdit::singleline(&mut self.query_filter)
                    .hint_text("🔍 Filter queries")
                    .desired_width(f32::INFINITY),
            );
        }

        // Name of the saved query shown in the active tab, for highlighting.
        let active_query = {
            let active = self.active_tab;
            self.tabs
                .iter_mut()
                .find(|t| Some(t.id()) == active)
                .and_then(downcast::<QueryDashboardTab>)
                .and_then(|q| q.saved_name().map(str::to_lowercase))
        };
        let filter = self.query_filter.trim().to_lowercase();
        let queries: Vec<SavedQuery> = self
            .app
            .queries
            .queries()
            .iter()
            .filter(|q| {
                filter.is_empty()
                    || q.name.to_lowercase().contains(&filter)
                    || q.folder.to_lowercase().contains(&filter)
                    || q.description.to_lowercase().contains(&filter)
            })
            .cloned()
            .collect();

        let mut action: Option<(QueryAction, String)> = None;
        let mut item = |ui: &mut Ui, q: &SavedQuery| {
            let selected = active_query.as_deref() == Some(q.name.to_lowercase().as_str());
            let lock = if q.read_only { "" } else { "  🔓" };
            let mut tip = q.name.clone();
            if !q.description.is_empty() {
                tip.push_str(&format!("\n{}", q.description));
            }
            tip.push_str(if q.read_only {
                "\nRead-only · click to open"
            } else {
                "\nWrite mode · click to open"
            });
            let response = ui
                .selectable_label(selected, format!("🔍 {}{lock}", q.name))
                .on_hover_text(tip);
            if response.clicked() {
                action = Some((QueryAction::Open, q.name.clone()));
            }
            response.context_menu(|ui| {
                for (label, a) in [
                    ("Open", QueryAction::Open),
                    ("Open in new tab", QueryAction::OpenNew),
                    ("Duplicate", QueryAction::Duplicate),
                    ("Rename…", QueryAction::Rename),
                    ("Delete…", QueryAction::Delete),
                ] {
                    if a == QueryAction::Rename {
                        ui.separator();
                    }
                    if ui.button(label).clicked() {
                        action = Some((a, q.name.clone()));
                    }
                }
            });
        };

        ScrollArea::vertical()
            .id_salt("saved-queries")
            .max_height(240.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                let mut i = 0;
                while i < queries.len() {
                    let folder = queries[i].folder.clone();
                    let group: Vec<&SavedQuery> = queries[i..]
                        .iter()
                        .take_while(|q| q.folder.eq_ignore_ascii_case(&folder))
                        .collect();
                    i += group.len();
                    if folder.is_empty() {
                        for q in group {
                            item(ui, q);
                        }
                    } else {
                        egui::CollapsingHeader::new(format!("📁 {folder}  ({})", group.len()))
                            .id_salt(("query-folder", folder.to_lowercase()))
                            .default_open(true)
                            .show(ui, |ui| {
                                for q in group {
                                    item(ui, q);
                                }
                            });
                    }
                }
                if queries.is_empty() {
                    ui.label(RichText::new("No matching queries.").weak());
                }
            });

        if let Some((a, name)) = action {
            match a {
                QueryAction::Open => {
                    self.open_saved_query(&name, false);
                }
                QueryAction::OpenNew => {
                    self.open_saved_query(&name, true);
                }
                QueryAction::Duplicate => match self.app.queries.duplicate(&name) {
                    Ok(change) => {
                        if let QueryStoreChange::Saved { name: copy, .. } = &change {
                            self.app.toasts.success(format!("Created \"{copy}\""));
                        }
                        self.queries_changed(change);
                    }
                    Err(e) => self.app.toasts.error(e.to_string()),
                },
                QueryAction::Rename => {
                    self.query_dialog = Some(QueryDialog::Rename {
                        name: name.clone(),
                        old: name,
                        error: None,
                    });
                }
                QueryAction::Delete => self.query_dialog = Some(QueryDialog::Delete(name)),
            }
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

        // Clicks go to the active tab when it works on one table, otherwise
        // they open the table in the Column Reorderer.
        let target = self
            .tabs
            .iter()
            .find(|t| Some(t.id()) == self.active_tab && t.picks_table());
        let target_name = target.map(|t| format!("{} {}", t.icon(), t.title()));
        let locked = target.and_then(|t| t.table_locked());
        let selected = match target {
            Some(t) => t.current_table().cloned(),
            None => self.reorder_tab().and_then(|t| t.selected().cloned()),
        };
        Frame::new()
            .fill(ui.visuals().faint_bg_color)
            .corner_radius(CornerRadius::same(4))
            .inner_margin(Margin::symmetric(6, 3))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    match &target_name {
                        Some(name) => {
                            ui.label(RichText::new("Click selects for").weak());
                            ui.label(RichText::new(name).strong());
                            if locked.is_some() {
                                chip(ui, "LOCKED", AMBER);
                            }
                        }
                        None => {
                            ui.label(RichText::new("Click opens in").weak());
                            ui.label(
                                RichText::new(format!(
                                    "{} {}",
                                    ToolKind::ColumnReorder.icon(),
                                    ToolKind::ColumnReorder.title()
                                ))
                                .strong(),
                            );
                        }
                    }
                });
            })
            .response
            .on_hover_text(match (&target_name, locked) {
                (Some(_), Some(why)) => why.to_owned(),
                (Some(name), None) => format!(
                    "Clicking a table uses it in the active tab ({name}). Switch tabs to send \
                     tables to another tool; right-click a table for more."
                ),
                (None, _) => "The active tab doesn't work on a single table, so clicking a \
                              table opens it in the Column Reorderer. Right-click a table for \
                              more."
                    .to_owned(),
            });
        ui.add_space(4.0);
        let hover = match (&target_name, locked) {
            (Some(_), Some(why)) => why.to_owned(),
            (Some(name), None) => format!("Click to use in {name}; right-click for more"),
            (None, _) => "Click to open in the Column Reorderer; right-click for more".to_owned(),
        };
        let filter = self.table_filter.to_lowercase();
        let mut pick = None;
        let mut open = None;
        let mut query_for = None;
        let mut purge_for = None;
        let mut remap_for = None;
        ScrollArea::vertical()
            .id_salt("tables")
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                let mut i = 0;
                while i < self.app.tables.len() {
                    let schema = self.app.tables[i].schema.clone();
                    let group: Vec<&TableSummary> = self.app.tables[i..]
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
                                let is_selected = selected.as_ref() == Some(t);
                                let response = ui
                                    .selectable_label(is_selected, &t.name)
                                    .on_hover_text(&hover);
                                if response.clicked() {
                                    pick = Some(t.clone());
                                }
                                response.context_menu(|ui| {
                                    if let Some(name) = &target_name
                                        && ui
                                            .add_enabled(
                                                locked.is_none(),
                                                egui::Button::new(format!("Use in {name}")),
                                            )
                                            .clicked()
                                    {
                                        pick = Some(t.clone());
                                    }
                                    if ui.button("Open in Column Reorderer").clicked() {
                                        open = Some(t.clone());
                                    }
                                    if ui.button("New query from this table").clicked() {
                                        query_for = Some(t.clone());
                                    }
                                    if ui
                                        .button(format!(
                                            "{} Cascade delete / purge rows…",
                                            ToolKind::CascadeDelete.icon()
                                        ))
                                        .on_hover_text(
                                            "Open the Cascade Delete tool with this table as the root",
                                        )
                                        .clicked()
                                    {
                                        purge_for = Some(t.clone());
                                    }
                                    if ui
                                        .button(format!(
                                            "{} Open in Key Remapper",
                                            ToolKind::KeyRemap.icon()
                                        ))
                                        .on_hover_text(
                                            "Change this table's key values and update every \
                                             referencing row",
                                        )
                                        .clicked()
                                    {
                                        remap_for = Some(t.clone());
                                    }
                                });
                            }
                        });
                }
                if self.app.tables.is_empty() && !self.tables_loading {
                    ui.label(RichText::new("No tables found.").weak());
                }
            });
        if let Some(t) = pick {
            if target_name.is_none() {
                open = Some(t);
            } else if let Some(why) = locked {
                self.app.status = why.to_owned();
            } else if selected.as_ref() != Some(&t) {
                let active = self.active_tab;
                let Self { tabs, app, .. } = self;
                if let Some(tab) = tabs.iter_mut().find(|tab| Some(tab.id()) == active) {
                    tab.pick_table(t, app);
                }
            }
        }
        if let Some(t) = open {
            let already = self
                .reorder_tab()
                .and_then(|r| r.selected().cloned())
                .as_ref()
                == Some(&t);
            if already {
                self.open_tool(ToolKind::ColumnReorder);
            } else {
                self.open_table_in_reorderer(t);
            }
        }
        if let Some(t) = query_for {
            self.new_query_for_table(&t);
        }
        if let Some(t) = purge_for {
            self.open_cascade_delete(t);
        }
        if let Some(t) = remap_for {
            self.open_key_remap(t);
        }
    }

    fn tab_strip(&mut self, ui: &mut Ui) {
        let mut activate = None;
        let mut close: Vec<TabId> = Vec::new();
        let mut new_query = false;
        let mut open_tool = None;
        let ids: Vec<TabId> = self.tabs.iter().map(|t| t.id()).collect();
        ScrollArea::horizontal()
            .id_salt("tab-strip")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    for (index, tab) in self.tabs.iter().enumerate() {
                        let id = tab.id();
                        let active = self.active_tab == Some(id);
                        let pinned = tab.holds_session();
                        let visuals = ui.visuals().clone();
                        let frame = Frame::new()
                            .fill(if active {
                                visuals.selection.bg_fill.gamma_multiply(0.35)
                            } else {
                                visuals.faint_bg_color
                            })
                            .stroke(Stroke::new(
                                1.0,
                                if active {
                                    visuals.selection.stroke.color
                                } else {
                                    visuals.widgets.noninteractive.bg_stroke.color
                                },
                            ))
                            .corner_radius(CornerRadius {
                                nw: 6,
                                ne: 6,
                                sw: 0,
                                se: 0,
                            })
                            .inner_margin(Margin::symmetric(6, 3));
                        // The tab's click area is registered *below* its
                        // contents, so the close button gets its own clicks.
                        let response = ui
                            .scope_builder(
                                egui::UiBuilder::new()
                                    .id_salt(("tab", id))
                                    .sense(egui::Sense::click()),
                                |ui| {
                                    frame.show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            let badge = tab.badge();
                                            let title = format!(
                                                "{} {}{}",
                                                tab.icon(),
                                                tab.title(),
                                                if tab.dirty() { " •" } else { "" }
                                            );
                                            let text = if active {
                                                RichText::new(title).strong()
                                            } else {
                                                RichText::new(title)
                                            };
                                            ui.add(egui::Label::new(text).selectable(false));
                                            chip(ui, badge.text(), badge.color());
                                            if tab.busy() {
                                                ui.add(egui::Spinner::new().size(12.0));
                                            }
                                            if tab.closable() {
                                                let button = ui
                                                    .add_enabled(
                                                        !pinned,
                                                        egui::Button::new("×").small().frame(false),
                                                    )
                                                    .on_hover_text(
                                                        "Close tab (Ctrl+W, middle-click)",
                                                    )
                                                    .on_disabled_hover_text(BUSY_TAB);
                                                if button.clicked() {
                                                    close.push(id);
                                                }
                                            }
                                        });
                                    });
                                },
                            )
                            .response
                            .on_hover_text(tab.tooltip());
                        if response.clicked() {
                            activate = Some(id);
                        }
                        if response.middle_clicked() && tab.closable() {
                            close.push(id);
                        }
                        response.context_menu(|ui| {
                            if ui
                                .add_enabled(tab.closable() && !pinned, egui::Button::new("Close"))
                                .on_disabled_hover_text(BUSY_TAB)
                                .clicked()
                            {
                                close.push(id);
                            }
                            let others: Vec<TabId> =
                                ids.iter().copied().filter(|&o| o != id).collect();
                            if ui
                                .add_enabled(!others.is_empty(), egui::Button::new("Close others"))
                                .clicked()
                            {
                                close.extend(others);
                            }
                            let right = &ids[index + 1..];
                            if ui
                                .add_enabled(
                                    !right.is_empty(),
                                    egui::Button::new("Close tabs to the right"),
                                )
                                .clicked()
                            {
                                close.extend_from_slice(right);
                            }
                            if ui.button("Close all").clicked() {
                                close.extend_from_slice(&ids);
                            }
                        });
                    }
                    ui.menu_button(RichText::new("+").strong(), |ui| {
                        if ui.button("🔍 New query").clicked() {
                            new_query = true;
                        }
                        ui.separator();
                        for kind in ToolKind::ALL {
                            if ui
                                .button(format!("{} {}", kind.icon(), kind.title()))
                                .on_hover_text(kind.description())
                                .clicked()
                            {
                                open_tool = Some(kind);
                            }
                        }
                    })
                    .response
                    .on_hover_text("Open a new query or tool tab");
                });
            });
        if let Some(id) = activate {
            self.active_tab = Some(id);
        }
        if !close.is_empty() {
            self.request_close(&close);
        }
        if new_query {
            self.new_query(None, String::new());
        }
        if let Some(kind) = open_tool {
            self.open_tool(kind);
        }
    }

    fn workspace(&mut self, ui: &mut Ui) {
        egui::Panel::top("tab-strip")
            .frame(Frame::NONE.inner_margin(Margin {
                left: 0,
                right: 0,
                top: 2,
                bottom: 0,
            }))
            .show(ui, |ui| {
                self.tab_strip(ui);
                ui.add_space(2.0);
            });
        let active = self.active_tab;
        let Self { tabs, app, .. } = self;
        match tabs.iter_mut().find(|t| Some(t.id()) == active) {
            Some(tab) => {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.inner_margin(Margin {
                        left: 0,
                        right: 0,
                        top: 6,
                        bottom: 0,
                    }))
                    .show(ui, |ui| tab.ui(ui, app));
            }
            None => {
                let mut new_query = false;
                let mut open_kind = None;
                ui.vertical_centered(|ui| {
                    ui.add_space(ui.available_height() / 3.0);
                    ui.label(RichText::new("No open tabs").size(18.0).weak());
                    ui.add_space(8.0);
                    if ui.button("🔍 New query").clicked() {
                        new_query = true;
                    }
                    for kind in ToolKind::ALL {
                        if ui
                            .button(format!("{} {}", kind.icon(), kind.title()))
                            .on_hover_text(kind.description())
                            .clicked()
                        {
                            open_kind = Some(kind);
                        }
                    }
                });
                if new_query {
                    self.new_query(None, String::new());
                }
                if let Some(kind) = open_kind {
                    self.open_tool(kind);
                }
            }
        }
    }

    fn query_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = &mut self.query_dialog else {
            return;
        };
        let mut close = false;
        let mut result: Option<Result<QueryStoreChange, String>> = None;
        let response = egui::Modal::new(Id::unique("query-dialog")).show(ctx, |ui| {
            ui.set_width(380.0);
            match dialog {
                QueryDialog::Rename { old, name, error } => {
                    ui.heading("Rename saved query");
                    ui.add_space(6.0);
                    let edit = ui.add(TextEdit::singleline(name).desired_width(f32::INFINITY));
                    edit.request_focus();
                    if let Some(e) = error {
                        ui.label(RichText::new(e.as_str()).color(RED));
                    }
                    ui.add_space(8.0);
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.button("Rename").clicked() || enter {
                                match self.app.queries.rename(old, name) {
                                    Ok(change) => result = Some(Ok(change)),
                                    Err(e) => *error = Some(e.to_string()),
                                }
                            }
                        });
                    });
                }
                QueryDialog::Delete(name) => {
                    ui.heading("Delete saved query?");
                    ui.add_space(6.0);
                    ui.label(format!(
                        "\"{name}\" will be removed from {}. Open tabs keep their copy as an unsaved query.",
                        self.app.queries.path().display()
                    ));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.button("Delete").clicked() {
                                result = Some(self.app.queries.remove(name).map_err(|e| e.to_string()));
                            }
                        });
                    });
                }
            }
        });
        if response.should_close() {
            close = true;
        }
        match result {
            Some(Ok(change)) => {
                self.app.toasts.success(match &change {
                    QueryStoreChange::Renamed { name, .. } => format!("Renamed to \"{name}\""),
                    QueryStoreChange::Deleted(name) => format!("Deleted \"{name}\""),
                    QueryStoreChange::Saved { name, .. } => format!("Saved \"{name}\""),
                });
                self.queries_changed(change);
                self.query_dialog = None;
            }
            Some(Err(e)) => {
                self.app.toasts.error(e);
                self.query_dialog = None;
            }
            None if close => self.query_dialog = None,
            None => {}
        }
    }

    fn close_dialog(&mut self, ctx: &egui::Context) {
        let Some(&id) = self.close_queue.first() else {
            return;
        };
        let Some(title) = self.tabs.iter().find(|t| t.id() == id).map(|t| t.title()) else {
            self.close_queue.remove(0);
            return;
        };
        let more = self.close_queue.len() - 1;
        let mut decision = None;
        let response = egui::Modal::new(Id::unique("close-tab")).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading("Discard unsaved changes?");
            ui.add_space(6.0);
            ui.label(format!("\"{title}\" has changes that are not saved."));
            if more > 0 {
                ui.label(
                    RichText::new(format!("{more} more tab(s) with unsaved changes follow."))
                        .weak(),
                );
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Keep open").clicked() {
                    decision = Some(false);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .button(RichText::new("Discard and close").color(RED))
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
                self.close_queue.remove(0);
                self.close_tab(id);
            }
            Some(false) => {
                self.close_queue.remove(0);
            }
            None => {}
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QueryAction {
    Open,
    OpenNew,
    Duplicate,
    Rename,
    Delete,
}

#[cfg(debug_assertions)]
impl WorkbenchApp {
    /// Drive `devtools::DevScript`: wait until idle, run the actions, settle,
    /// screenshot, close.
    ///
    /// Actions: `light`, `dark`, `askdelete`, `query=NAME`, `newquery`,
    /// `tab=N` (activate the N-th tab), `table=SCHEMA.NAME`, `purge=SCHEMA.NAME`,
    /// `remap=SCHEMA.NAME`,
    /// `click=X:Y` / `rclick=X:Y` / `mclick=X:Y` (synthetic mouse clicks, in
    /// screenshot pixels), `ctrlw`, `wait=MS`; anything else is
    /// passed to the active tab (`optimize`, `reverse`, `dryrun`, `confirm`,
    /// `run`, `editsql`, `inspect`, `writemode`).
    fn run_dev_script(&mut self, ctx: &egui::Context) {
        let waiting_for_table = {
            let Self { tabs, app, .. } = self;
            tabs.iter_mut()
                .find_map(downcast::<ColumnReorderTab>)
                .is_some_and(|t| t.waiting_for_table(app))
        };
        let idle = !matches!(self.conn, ConnState::Connecting)
            && !waiting_for_table
            && !self.tables_loading
            && !self.tabs.iter().any(|t| t.busy());
        let Some(dev) = &mut self.dev else { return };
        ctx.request_repaint();
        if dev.is_done() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if !idle || dev.shot_requested || !dev.input.is_empty() {
            return;
        }
        if let Some(until) = dev.wait_until {
            let now = std::time::Instant::now();
            if now < until {
                ctx.request_repaint_after(until - now);
                return;
            }
            dev.wait_until = None;
        }
        if let Some(action) = dev.actions.get(dev.next_action).cloned() {
            dev.next_action += 1;
            dev.settle_frames = 0;
            match action.split_once('=') {
                Some(("query", name)) => {
                    self.open_saved_query(name, false);
                }
                Some(("wait", ms)) => {
                    let ms = ms.parse().unwrap_or(1000);
                    dev.wait_until =
                        Some(std::time::Instant::now() + std::time::Duration::from_millis(ms));
                }
                Some((kind @ ("click" | "rclick" | "mclick"), pos)) => {
                    if let Some(pos) = super::devtools::DevScript::parse_pos(pos) {
                        let button = match kind {
                            "rclick" => egui::PointerButton::Secondary,
                            "mclick" => egui::PointerButton::Middle,
                            _ => egui::PointerButton::Primary,
                        };
                        dev.queue_click(pos, button);
                    }
                }
                Some(("tab", n)) => {
                    if let Some(t) = n.parse::<usize>().ok().and_then(|n| self.tabs.get(n)) {
                        self.active_tab = Some(t.id());
                    }
                }
                Some(("table", t)) => {
                    if let Some((schema, name)) = t.split_once('.') {
                        self.open_table_in_reorderer(TableSummary {
                            schema: schema.into(),
                            name: name.into(),
                        });
                    }
                }
                Some(("purge", t)) => {
                    if let Some((schema, name)) = t.split_once('.') {
                        self.open_cascade_delete(TableSummary {
                            schema: schema.into(),
                            name: name.into(),
                        });
                    }
                }
                Some(("remap", t)) => {
                    if let Some((schema, name)) = t.split_once('.') {
                        self.open_key_remap(TableSummary {
                            schema: schema.into(),
                            name: name.into(),
                        });
                    }
                }
                _ => match action.as_str() {
                    "light" | "dark" => {
                        let theme = if action == "light" {
                            ThemeChoice::Light
                        } else {
                            ThemeChoice::Dark
                        };
                        self.persisted.theme = theme;
                        ctx.set_theme(theme.preference());
                    }
                    "askdelete" => {
                        self.delete_request =
                            self.store.connections().first().map(|c| c.name.clone());
                    }
                    "newquery" => self.new_query(None, String::new()),
                    "ctrlw" => dev.queue_key(egui::Key::W, egui::Modifiers::COMMAND),
                    "refresh" => self.reload_tables(),
                    other => {
                        let active = self.active_tab;
                        let Self { tabs, app, .. } = self;
                        if let Some(tab) = tabs.iter_mut().find(|t| Some(t.id()) == active) {
                            if let Some(t) = downcast::<ColumnReorderTab>(tab) {
                                t.dev_action(other, app);
                            } else if let Some(t) = downcast::<QueryDashboardTab>(tab) {
                                t.dev_action(other, app);
                            } else if let Some(t) = downcast::<CascadeDeleteTab>(tab) {
                                t.dev_action(other, app);
                            } else if let Some(t) = downcast::<KeyRemapTab>(tab) {
                                t.dev_action(other, app);
                            }
                        }
                    }
                },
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

impl eframe::App for WorkbenchApp {
    #[cfg(debug_assertions)]
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if let Some(batch) = self.dev.as_mut().and_then(|d| d.input.pop_front()) {
            // Positions are screenshot pixels; egui wants points.
            let ppp = ctx.pixels_per_point();
            raw_input.events.extend(batch.into_iter().map(|e| match e {
                egui::Event::PointerMoved(p) => {
                    egui::Event::PointerMoved((p.to_vec2() / ppp).to_pos2())
                }
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers,
                } => egui::Event::PointerButton {
                    pos: (pos.to_vec2() / ppp).to_pos2(),
                    button,
                    pressed,
                    modifiers,
                },
                other => other,
            }));
            ctx.request_repaint();
        }
    }

    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_events();
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        // Ctrl+W closes the active tab (not while a dialog is open).
        let close_shortcut = egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::W);
        if ctx.memory(|m| m.top_modal_layer().is_none())
            && ctx.input_mut(|i| i.consume_shortcut(&close_shortcut))
            && let Some(id) = self.active_tab
        {
            self.request_close(&[id]);
        }

        egui::Panel::top("connection")
            .frame(Frame::side_top_panel(ui.style()).inner_margin(Margin::symmetric(8, 6)))
            .show(ui, |ui| self.connection_bar(ui));

        egui::Panel::bottom("status")
            .frame(Frame::side_top_panel(ui.style()).inner_margin(Margin::symmetric(8, 3)))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&self.app.status).small());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(concat!("pg-workbench v", env!("CARGO_PKG_VERSION")))
                                .small()
                                .weak(),
                        );
                        ui.separator();
                        self.theme_selector(ui);
                    });
                });
            });

        egui::Panel::left("sidebar")
            .resizable(true)
            .default_size(280.0)
            .size_range(180.0..=500.0)
            .show(ui, |ui| {
                self.connections_section(ui);
                ui.separator();
                self.library_section(ui);
                ui.separator();
                self.table_sidebar(ui);
            });

        egui::CentralPanel::default()
            .frame(Frame::central_panel(ui.style()).inner_margin(Margin {
                left: 8,
                right: 0,
                top: 4,
                bottom: 0,
            }))
            .show(ui, |ui| self.workspace(ui));

        {
            let active = self.active_tab;
            let Self { tabs, app, .. } = self;
            if let Some(tab) = tabs.iter_mut().find(|t| Some(t.id()) == active) {
                tab.modals(&ctx, app);
            }
        }
        self.delete_dialog(&ctx);
        self.query_dialog(&ctx);
        self.close_dialog(&ctx);
        self.handle_requests();
        self.app.toasts.show(&ctx);

        #[cfg(debug_assertions)]
        self.run_dev_script(&ctx);

        // Keep spinners animating while background work is pending.
        if self.tables_loading
            || matches!(self.conn, ConnState::Connecting)
            || self.tabs.iter().any(|t| t.busy())
        {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        self.persisted.verify_row_count = self.app.verify_row_count;
        self.persisted.reorder_open = self
            .tabs
            .iter_mut()
            .any(|t| downcast::<ColumnReorderTab>(t).is_some());
        self.persisted.open_queries = self
            .tabs
            .iter_mut()
            .filter_map(|t| {
                downcast::<QueryDashboardTab>(t).and_then(|q| q.saved_name().map(str::to_owned))
            })
            .collect();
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
    fn saved_query_flags() {
        let args = ["--query", "Big orders", "--queries", "/tmp/q.toml"].map(String::from);
        let o = StartupOptions::parse(args, env(&[])).unwrap();
        assert_eq!(o.query.as_deref(), Some("Big orders"));
        assert_eq!(o.queries_file, Some(PathBuf::from("/tmp/q.toml")));
        assert!(!o.connect, "--query alone does not connect");
        assert!(StartupOptions::parse(["--query".into()], env(&[])).is_err());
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
