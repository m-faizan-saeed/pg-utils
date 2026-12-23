//! Workspace tabs.
//!
//! Every tool is a [`ToolTab`]. The shell (`ui::app`) owns the connection
//! bar, the sidebar and the tab strip, and hands each tab a shared
//! [`AppContext`]: the database handle, the runtime, the connection state,
//! the saved-query store, the clipboard, toasts and the status line.
//!
//! Adding a tool:
//! 1. implement [`ToolTab`] in a new module here;
//! 2. add a [`ToolKind`] variant (title, icon, description) and construct the
//!    tab in `ToolKind::open`, which is what the sidebar launcher and the
//!    tab strip's `+` menu use.

pub mod cascade_delete;
pub mod column_reorder;
pub mod key_remap;
pub mod query_dashboard;

use std::any::Any;
use std::path::PathBuf;

use egui::{Color32, CornerRadius, Frame, Margin, RichText, Stroke, Ui};
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use super::toast::Toasts;
use crate::db::{DbEvent, DbHandle, ServerInfo};
use crate::model::TableSummary;
use crate::model::purge::{SafetyWarning, Severity};
use crate::storage::queries::{QueryStore, QueryStoreChange};

pub use cascade_delete::CascadeDeleteTab;
pub use column_reorder::ColumnReorderTab;
pub use key_remap::KeyRemapTab;
pub use query_dashboard::QueryDashboardTab;

pub type TabId = u64;

/// What the tab strip shows as the tab's badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabBadge {
    Tool,
    Query,
}

impl TabBadge {
    pub fn text(self) -> &'static str {
        match self {
            Self::Tool => "Tool",
            Self::Query => "Query",
        }
    }

    pub fn color(self) -> Color32 {
        match self {
            Self::Tool => Color32::from_rgb(0xa0, 0x70, 0xe0),
            Self::Query => Color32::from_rgb(0x4a, 0x90, 0xe2),
        }
    }
}

/// Tools that can be opened from the launcher. Query dashboards are opened
/// from saved queries (or "New query") instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    ColumnReorder,
    CascadeDelete,
    KeyRemap,
}

impl ToolKind {
    pub const ALL: [ToolKind; 3] = [Self::ColumnReorder, Self::CascadeDelete, Self::KeyRemap];

    pub fn title(self) -> &'static str {
        match self {
            Self::ColumnReorder => "Column Reorderer",
            Self::CascadeDelete => "Cascade Delete / Purge",
            Self::KeyRemap => "Key / Value Remapper",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Self::ColumnReorder => "☰",
            Self::CascadeDelete => "🗑",
            Self::KeyRemap => "🔑",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::ColumnReorder => {
                "Reorder a table's columns with a safe, atomic migration script."
            }
            Self::CascadeDelete => {
                "Delete rows together with every row that depends on them through \
                 foreign keys: preview, back up, dry run, then purge in one transaction."
            }
            Self::KeyRemap => {
                "Change primary-key or UNIQUE values (renumber ids, rename codes) and update \
                 every referencing row in one collision-safe transaction."
            }
        }
    }

    /// Single-instance tools are focused instead of opened twice.
    pub fn single_instance(self) -> bool {
        match self {
            Self::ColumnReorder => true,
            Self::CascadeDelete | Self::KeyRemap => false,
        }
    }

    pub fn open(self, id: TabId) -> Box<dyn ToolTab> {
        match self {
            Self::ColumnReorder => Box::new(ColumnReorderTab::new(id)),
            Self::CascadeDelete => Box::new(CascadeDeleteTab::new(id)),
            Self::KeyRemap => Box::new(KeyRemapTab::new(id)),
        }
    }
}

/// Connection lifecycle notifications broadcast to every tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionChange {
    Connected,
    Disconnected,
    /// About to connect to a different server/database/user: anything tied
    /// to the old database should be forgotten.
    TargetChanged,
}

/// Result of a background file save (native dialog + write).
pub enum FileEvent {
    /// A file, or a folder of files, was written.
    Saved(PathBuf),
    Failed(String),
}

/// Requests from a tab to the shell, handled after the frame's UI pass.
pub enum ShellRequest {
    /// The saved-query store changed; tell every tab.
    QueriesChanged(QueryStoreChange),
}

/// A background "save as" request.
pub struct SaveFile {
    pub title: &'static str,
    pub file_name: String,
    pub filter_name: &'static str,
    pub extensions: &'static [&'static str],
    pub contents: String,
}

/// State shared by the shell and all tabs.
pub struct AppContext {
    pub runtime: Handle,
    pub db: DbHandle,
    /// `Some` while connected.
    pub server: Option<ServerInfo>,
    /// `host:port` of the current connection, for confirmations.
    pub endpoint: String,
    /// Status bar text.
    pub status: String,
    pub toasts: Toasts,
    pub queries: QueryStore,
    /// Column reorderer option, remembered between runs.
    pub verify_row_count: bool,
    /// Tables of the connected database (sidebar list, table pickers).
    pub tables: Vec<TableSummary>,
    pub requests: Vec<ShellRequest>,
    clipboard: Option<arboard::Clipboard>,
    file_tx: mpsc::UnboundedSender<FileEvent>,
    next_id: u64,
}

impl AppContext {
    pub fn new(
        runtime: Handle,
        db: DbHandle,
        queries: QueryStore,
        file_tx: mpsc::UnboundedSender<FileEvent>,
    ) -> Self {
        Self {
            runtime,
            db,
            server: None,
            endpoint: String::new(),
            status: "Not connected".into(),
            toasts: Toasts::default(),
            queries,
            verify_row_count: true,
            tables: Vec::new(),
            requests: Vec::new(),
            clipboard: None,
            file_tx,
            next_id: 1,
        }
    }

    /// Unique id for tabs and query runs.
    pub fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn connected(&self) -> Option<&ServerInfo> {
        self.server.as_ref()
    }

    /// Put text on the system clipboard (arboard, falling back to egui's
    /// clipboard integration).
    pub fn copy_text(&mut self, ctx: &egui::Context, text: String) {
        if self.clipboard.is_none() {
            self.clipboard = arboard::Clipboard::new().ok();
        }
        let copied = self
            .clipboard
            .as_mut()
            .is_some_and(|c| c.set_text(text.clone()).is_ok());
        if !copied {
            ctx.copy_text(text);
        }
    }

    /// Ask for a file name with the native dialog and write `file.contents`
    /// there, off the UI thread. The outcome arrives as a [`FileEvent`].
    pub fn save_file(&self, ctx: &egui::Context, file: SaveFile) {
        let tx = self.file_tx.clone();
        let ctx = ctx.clone();
        self.runtime.spawn(async move {
            let picked = rfd::AsyncFileDialog::new()
                .set_title(file.title)
                .set_file_name(&file.file_name)
                .add_filter(file.filter_name, file.extensions)
                .save_file()
                .await;
            if let Some(handle) = picked {
                let path = handle.path().to_path_buf();
                let event = match tokio::fs::write(&path, file.contents).await {
                    Ok(()) => FileEvent::Saved(path),
                    Err(e) => FileEvent::Failed(format!("{}: {e}", path.display())),
                };
                let _ = tx.send(event);
                ctx.request_repaint();
            }
        });
    }
}

impl AppContext {
    /// Ask for a folder with the native dialog and write `files` (name,
    /// contents) into it, off the UI thread. Existing files are replaced.
    pub fn save_files_to_folder(
        &self,
        ctx: &egui::Context,
        title: &'static str,
        files: Vec<(String, String)>,
    ) {
        let tx = self.file_tx.clone();
        let ctx = ctx.clone();
        self.runtime.spawn(async move {
            let Some(folder) = rfd::AsyncFileDialog::new()
                .set_title(title)
                .pick_folder()
                .await
            else {
                return;
            };
            let folder = folder.path().to_path_buf();
            let mut event = FileEvent::Saved(folder.clone());
            for (name, contents) in files {
                let path = folder.join(&name);
                if let Err(e) = tokio::fs::write(&path, contents).await {
                    event = FileEvent::Failed(format!("{}: {e}", path.display()));
                    break;
                }
            }
            let _ = tx.send(event);
            ctx.request_repaint();
        });
    }
}

/// A tool hosted in the tabbed workspace.
pub trait ToolTab: Any {
    fn id(&self) -> TabId;
    fn title(&self) -> String;
    fn icon(&self) -> &'static str;
    fn badge(&self) -> TabBadge;
    /// The launcher entry this tab belongs to (`None` for query tabs).
    fn tool_kind(&self) -> Option<ToolKind> {
        None
    }
    /// Longer text for the tab's hover tooltip.
    fn tooltip(&self) -> String {
        self.title()
    }
    fn closable(&self) -> bool {
        true
    }
    /// Work in flight (spinner on the tab, keeps the UI repainting).
    fn busy(&self) -> bool {
        false
    }
    /// Unsaved changes; closing asks first.
    fn dirty(&self) -> bool {
        false
    }
    /// The main session is in use (e.g. a migration); disconnecting and
    /// switching connections are disabled meanwhile.
    fn holds_session(&self) -> bool {
        false
    }
    /// The tab works on one table, chosen by clicking it in the sidebar's
    /// table list while the tab is active.
    fn picks_table(&self) -> bool {
        false
    }
    /// The table the tab works on (highlighted in the sidebar).
    fn current_table(&self) -> Option<&TableSummary> {
        None
    }
    /// Why the table can't be changed right now (work in progress).
    fn table_locked(&self) -> Option<&'static str> {
        None
    }
    /// Use `table` (a sidebar click). Only called when `picks_table()` and
    /// not `table_locked()`.
    fn pick_table(&mut self, _table: TableSummary, _app: &mut AppContext) {}
    /// Draw the tab's content (only called for the active tab).
    fn ui(&mut self, ui: &mut Ui, app: &mut AppContext);
    /// Modal dialogs (only called for the active tab).
    fn modals(&mut self, _ctx: &egui::Context, _app: &mut AppContext) {}
    /// Offered every database event the shell doesn't handle itself; take
    /// it (`event.take()`) to consume it.
    fn on_db_event(&mut self, _event: &mut Option<DbEvent>, _app: &mut AppContext) {}
    fn on_connection(&mut self, _change: ConnectionChange, _app: &mut AppContext) {}
    fn on_queries_changed(&mut self, _change: &QueryStoreChange, _app: &mut AppContext) {}
    /// Called before the tab is closed (cancel work, etc.).
    fn on_close(&mut self, _app: &mut AppContext) {}
    fn as_any_mut(&mut self) -> &mut dyn Any;
}

/// Downcast helper for the shell.
pub fn downcast<T: ToolTab>(tab: &mut Box<dyn ToolTab>) -> Option<&mut T> {
    tab.as_any_mut().downcast_mut::<T>()
}

// ---- shared widgets ---------------------------------------------------------------

pub const RED: Color32 = Color32::from_rgb(0xe0, 0x50, 0x50);
pub const GREEN: Color32 = Color32::from_rgb(0x40, 0xb0, 0x60);
pub const AMBER: Color32 = Color32::from_rgb(0xe0, 0xa0, 0x20);
pub const BLUE: Color32 = Color32::from_rgb(0x4a, 0x90, 0xe2);

pub fn severity_color(severity: Severity) -> Color32 {
    match severity {
        Severity::Info => BLUE,
        Severity::Warning => AMBER,
        Severity::Blocker => RED,
    }
}

/// One safety warning: severity chip, title, detail.
pub fn warning_row(ui: &mut Ui, w: &SafetyWarning) {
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

/// A red box with a title and selectable, monospace details.
pub fn error_frame(ui: &mut Ui, title: &str, detail: &str) {
    Frame::new()
        .fill(Color32::from_rgb(0x70, 0x20, 0x20).gamma_multiply(0.3))
        .stroke(Stroke::new(1.0, RED))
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

/// A small coloured chip (tab badges, folder tags).
pub fn chip(ui: &mut Ui, text: &str, color: Color32) -> egui::Response {
    let dark = ui.visuals().dark_mode;
    let (bg, fg) = if dark {
        (color.gamma_multiply(0.25), color)
    } else {
        let darken = |c: u8| (f32::from(c) * 0.5) as u8;
        (
            color.gamma_multiply(0.18),
            Color32::from_rgb(darken(color.r()), darken(color.g()), darken(color.b())),
        )
    };
    Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0, color.gamma_multiply(0.6)))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(4, 0))
        .show(ui, |ui| {
            ui.label(RichText::new(text).small().strong().color(fg));
        })
        .response
}
