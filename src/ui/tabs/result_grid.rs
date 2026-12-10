//! Query results: a virtualized, sortable, filterable table plus a row
//! inspector.
//!
//! Only the visible rows are laid out each frame (`TableBody::rows`), so
//! tens of thousands of rows scroll smoothly. Filtering and sorting work on
//! an index vector that is rebuilt only when the filter or sort changes.

use std::cmp::Ordering;

use egui::{Align, Layout, RichText, ScrollArea, Sense, TextEdit, Ui};
use egui_extras::{Column, TableBuilder};

use super::{AppContext, GREEN, RED, TabId};
use crate::query::QueryOutput;
use crate::query::decode::{Cell, ColumnStyle};

/// Longest text laid out in a cell; the inspector shows everything.
const CELL_DISPLAY_CHARS: usize = 300;

pub struct ResultGrid {
    pub output: QueryOutput,
    /// Distinguishes runs so column widths reset when the columns change.
    run: u64,
    filter: String,
    /// (column, ascending)
    sort: Option<(usize, bool)>,
    /// Indices into `output.rows`, filtered and sorted.
    view: Vec<usize>,
    view_key: Option<(String, Option<(usize, bool)>)>,
    /// Row (index into `output.rows`) shown in the inspector.
    pub inspected: Option<usize>,
    initial_widths: Vec<f32>,
}

impl ResultGrid {
    pub fn new(output: QueryOutput, run: u64) -> Self {
        let initial_widths = output
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| {
                // Rough width from the header and the first rows' text.
                let longest = output
                    .rows
                    .iter()
                    .take(200)
                    .filter_map(|r| r.get(i)?.text.as_ref())
                    .map(|t| t.chars().count().min(60))
                    .max()
                    .unwrap_or(4)
                    .max(c.name.chars().count() + 2)
                    .max(c.type_name.chars().count());
                (longest as f32 * 7.5 + 18.0).clamp(60.0, 420.0)
            })
            .collect();
        let mut grid = Self {
            output,
            run,
            filter: String::new(),
            sort: None,
            view: Vec::new(),
            view_key: None,
            inspected: None,
            initial_widths,
        };
        grid.refresh_view();
        grid
    }

    /// Rows as displayed (filtered and sorted).
    pub fn visible_rows(&self) -> impl Iterator<Item = &[Cell]> {
        self.view.iter().map(|&i| self.output.rows[i].as_slice())
    }

    /// Index (into `output.rows`) of the first displayed row.
    pub fn first_visible(&self) -> Option<usize> {
        self.view.first().copied()
    }

    pub fn visible_count(&self) -> usize {
        self.view.len()
    }

    fn refresh_view(&mut self) {
        let key = (self.filter.clone(), self.sort);
        if self.view_key.as_ref() == Some(&key) {
            return;
        }
        let needle = self.filter.trim().to_lowercase();
        let rows = &self.output.rows;
        let mut view: Vec<usize> = if needle.is_empty() {
            (0..rows.len()).collect()
        } else {
            (0..rows.len())
                .filter(|&i| {
                    rows[i].iter().any(|c| {
                        c.text
                            .as_deref()
                            .is_some_and(|t| t.to_lowercase().contains(&needle))
                    })
                })
                .collect()
        };
        if let Some((col, ascending)) = self.sort {
            view.sort_by(|&a, &b| {
                let ord = compare_cells(&rows[a][col], &rows[b][col]);
                if ascending { ord } else { ord.reverse() }
            });
        }
        self.view = view;
        self.view_key = Some(key);
    }

    /// Filter box and the "n of m rows" counter.
    pub fn filter_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let response = ui.add(
                TextEdit::singleline(&mut self.filter)
                    .hint_text("🔍 Filter rows (all columns)")
                    .desired_width(280.0),
            );
            if !self.filter.is_empty()
                && ui.small_button("✖").on_hover_text("Clear filter").clicked()
            {
                self.filter.clear();
            }
            if response.changed() || self.filter.is_empty() {
                self.refresh_view();
            }
            let total = self.output.rows.len();
            let shown = self.view.len();
            ui.label(
                RichText::new(if shown == total {
                    format!("{total} rows")
                } else {
                    format!("{shown} of {total} rows")
                })
                .weak(),
            );
            if let Some((col, asc)) = self.sort
                && let Some(c) = self.output.columns.get(col)
            {
                ui.label(
                    RichText::new(format!(
                        "· sorted by {} {}",
                        c.name,
                        if asc { "ascending" } else { "descending" }
                    ))
                    .weak(),
                );
                if ui.small_button("✖").on_hover_text("Clear sort").clicked() {
                    self.sort = None;
                    self.refresh_view();
                }
            }
            ui.label(
                RichText::new("· click a cell to copy, double-click a row to inspect")
                    .small()
                    .weak(),
            );
        });
    }

    /// The table. Clicking a cell copies it; double-clicking opens the
    /// inspector.
    pub fn table(&mut self, ui: &mut Ui, tab: TabId, app: &mut AppContext) {
        self.refresh_view();
        let columns = &self.output.columns;
        let rows = &self.output.rows;
        let view = &self.view;
        let inspected = self.inspected;
        let mut header_clicked = None;
        let mut copy: Option<(usize, usize)> = None;
        let mut inspect: Option<usize> = None;

        let body_height = ui.text_style_height(&egui::TextStyle::Body).max(14.0) + 4.0;
        let number_width = (format!("{}", rows.len()).len() as f32 * 8.0 + 16.0).max(36.0);
        let weak = ui.visuals().weak_text_color();

        ScrollArea::horizontal()
            .id_salt(("grid-h", tab, self.run))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let mut builder = TableBuilder::new(ui)
                    .id_salt(("grid", tab, self.run))
                    .striped(true)
                    .resizable(true)
                    .sense(Sense::click())
                    .cell_layout(Layout::left_to_right(Align::Center))
                    .auto_shrink([false, false])
                    .min_scrolled_height(0.0)
                    .column(Column::exact(number_width));
                for &w in &self.initial_widths {
                    builder = builder.column(Column::initial(w).at_least(40.0).clip(true));
                }
                builder
                    .header(36.0, |mut header| {
                        header.col(|ui| {
                            ui.label(RichText::new("#").weak());
                        });
                        for (i, c) in columns.iter().enumerate() {
                            let arrow = match self.sort {
                                Some((col, true)) if col == i => " ⏶",
                                Some((col, false)) if col == i => " ⏷",
                                _ => "",
                            };
                            let (_, response) = header.col(|ui| {
                                ui.vertical(|ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(format!("{}{arrow}", c.name)).strong(),
                                        )
                                        .selectable(false)
                                        .truncate(),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&c.type_name).small().color(weak),
                                        )
                                        .selectable(false)
                                        .truncate(),
                                    );
                                });
                            });
                            if response
                                .on_hover_text(format!(
                                    "{} ({})\nClick to sort",
                                    c.name, c.type_name
                                ))
                                .clicked()
                            {
                                header_clicked = Some(i);
                            }
                        }
                    })
                    .body(|body| {
                        body.rows(body_height, view.len(), |mut row| {
                            let index = view[row.index()];
                            row.set_selected(inspected == Some(index));
                            let cells = &rows[index];
                            row.col(|ui| {
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(
                                        RichText::new((index + 1).to_string())
                                            .monospace()
                                            .small()
                                            .color(weak),
                                    );
                                });
                            });
                            for (i, cell) in cells.iter().enumerate() {
                                let style = columns.get(i).map_or(ColumnStyle::Text, |c| c.style);
                                let (_, response) = row.col(|ui| cell_ui(ui, cell, style));
                                if response.double_clicked() {
                                    inspect = Some(index);
                                } else if response.clicked() {
                                    copy = Some((index, i));
                                }
                            }
                        });
                    });
            });

        if let Some(col) = header_clicked {
            // none -> ascending -> descending -> none
            self.sort = match self.sort {
                Some((c, true)) if c == col => Some((col, false)),
                Some((c, false)) if c == col => None,
                _ => Some((col, true)),
            };
            self.refresh_view();
        }
        if let Some(row) = inspect {
            self.inspected = Some(row);
        }
        if let Some((row, col)) = copy {
            let cell = &self.output.rows[row][col];
            let name = &self.output.columns[col].name;
            match &cell.text {
                Some(text) => {
                    app.copy_text(ui.ctx(), text.clone());
                    let preview: String = text.chars().take(40).collect();
                    let ellipsis = if text.chars().count() > 40 { "…" } else { "" };
                    app.toasts
                        .success(format!("Copied {name}: {preview}{ellipsis}"));
                }
                None => {
                    app.copy_text(ui.ctx(), String::new());
                    app.toasts
                        .info(format!("{name} is NULL (copied empty text)"));
                }
            }
        }
    }

    /// Side panel with every `column: value` pair of the inspected row.
    pub fn inspector(&mut self, ui: &mut Ui, app: &mut AppContext) {
        let Some(row) = self.inspected else { return };
        let Some(cells) = self.output.rows.get(row) else {
            self.inspected = None;
            return;
        };
        let pos = self.view.iter().position(|&i| i == row);
        let mut go_to = None;
        let mut close = false;
        ui.horizontal(|ui| {
            ui.heading(format!("Row {}", row + 1));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .button("✖")
                    .on_hover_text("Close the inspector")
                    .clicked()
                {
                    close = true;
                }
                let next = pos.and_then(|p| self.view.get(p + 1)).copied();
                if ui
                    .add_enabled(next.is_some(), egui::Button::new("▶"))
                    .on_hover_text("Next row")
                    .clicked()
                {
                    go_to = next;
                }
                let prev = pos
                    .and_then(|p| p.checked_sub(1))
                    .and_then(|p| self.view.get(p))
                    .copied();
                if ui
                    .add_enabled(prev.is_some(), egui::Button::new("◀"))
                    .on_hover_text("Previous row")
                    .clicked()
                {
                    go_to = prev;
                }
            });
        });
        if ui
            .button("📋 Copy row as JSON")
            .on_hover_text("Copy this row as a JSON object")
            .clicked()
        {
            let json = crate::query::export::to_json(
                &self.output.columns,
                std::iter::once(cells.as_slice()),
            );
            // A one-element array: strip the brackets for a single object.
            let object = json
                .trim()
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .map(|s| unindent(s.trim_matches('\n')))
                .unwrap_or(json);
            app.copy_text(ui.ctx(), object);
            app.toasts.success("Row copied as JSON");
        }
        ui.separator();
        ScrollArea::vertical()
            .id_salt("inspector")
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                for (c, cell) in self.output.columns.iter().zip(cells) {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&c.name).strong());
                        ui.label(RichText::new(&c.type_name).small().weak());
                    });
                    match &cell.text {
                        None => {
                            null_badge(ui);
                        }
                        Some(text) => {
                            let shown = if c.style == ColumnStyle::Json {
                                serde_json::from_str::<serde_json::Value>(text)
                                    .ok()
                                    .and_then(|v| serde_json::to_string_pretty(&v).ok())
                                    .unwrap_or_else(|| text.clone())
                            } else {
                                text.clone()
                            };
                            let rich = match c.style {
                                ColumnStyle::Text => RichText::new(shown),
                                _ => RichText::new(shown).monospace(),
                            };
                            let response = ui.add(egui::Label::new(rich).selectable(true).wrap());
                            response.context_menu(|ui| {
                                if ui.button("Copy value").clicked() {
                                    app.copy_text(ui.ctx(), text.clone());
                                    app.toasts.success(format!("Copied {}", c.name));
                                }
                            });
                        }
                    }
                    ui.add_space(6.0);
                }
            });
        if close {
            self.inspected = None;
        } else if let Some(r) = go_to {
            self.inspected = Some(r);
        }
    }
}

/// Remove one level (two spaces) of indentation added by the array wrapper.
fn unindent(s: &str) -> String {
    s.lines()
        .map(|l| l.strip_prefix("  ").unwrap_or(l))
        .collect::<Vec<_>>()
        .join("\n")
}

/// NULLs last when ascending; numbers numerically, everything else by text.
fn compare_cells(a: &Cell, b: &Cell) -> Ordering {
    match (&a.text, &b.text) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(x), Some(y)) => match (a.num, b.num) {
            (Some(p), Some(q)) => p.total_cmp(&q),
            _ => x.cmp(y),
        },
    }
}

fn null_badge(ui: &mut Ui) -> egui::Response {
    let weak = ui.visuals().weak_text_color();
    egui::Frame::new()
        .stroke(egui::Stroke::new(1.0, weak.gamma_multiply(0.5)))
        .corner_radius(egui::CornerRadius::same(3))
        .inner_margin(egui::Margin::symmetric(3, 0))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(RichText::new("NULL").italics().small().color(weak))
                    .selectable(false),
            );
        })
        .response
}

/// One line of display text: long values cut, line breaks shown as `↵`.
fn display_text(text: &str) -> String {
    let mut s: String = text.chars().take(CELL_DISPLAY_CHARS).collect();
    if s.contains(['\n', '\r']) {
        s = s.replace("\r\n", "↵").replace(['\n', '\r'], "↵");
    }
    if text.chars().nth(CELL_DISPLAY_CHARS).is_some() {
        s.push('…');
    }
    s
}

fn cell_ui(ui: &mut Ui, cell: &Cell, style: ColumnStyle) {
    let Some(text) = &cell.text else {
        null_badge(ui);
        return;
    };
    let label = |rich: RichText| egui::Label::new(rich).selectable(false).truncate();
    match style {
        ColumnStyle::Number => {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add(label(RichText::new(display_text(text)).monospace()));
            });
        }
        ColumnStyle::Bool => {
            let (icon, color) = match text.as_str() {
                "true" => ("✔ true", GREEN),
                "false" => ("✖ false", RED.gamma_multiply(0.85)),
                _ => (text.as_str(), ui.visuals().text_color()),
            };
            ui.add(label(RichText::new(icon).color(color)));
        }
        ColumnStyle::Json | ColumnStyle::Mono => {
            ui.add(label(RichText::new(display_text(text)).monospace()));
        }
        ColumnStyle::Text => {
            ui.add(label(RichText::new(display_text(text))));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::ResultColumn;
    use std::time::Duration;

    fn grid() -> ResultGrid {
        let cell = |t: Option<&str>, n: Option<f64>| Cell {
            text: t.map(str::to_owned),
            num: n,
        };
        ResultGrid::new(
            QueryOutput {
                columns: vec![
                    ResultColumn {
                        name: "n".into(),
                        type_name: "int4".into(),
                        style: ColumnStyle::Number,
                    },
                    ResultColumn {
                        name: "s".into(),
                        type_name: "text".into(),
                        style: ColumnStyle::Text,
                    },
                ],
                rows: vec![
                    vec![cell(Some("10"), Some(10.0)), cell(Some("Apple"), None)],
                    vec![cell(Some("9"), Some(9.0)), cell(None, None)],
                    vec![cell(None, None), cell(Some("banana"), None)],
                ],
                truncated: false,
                rows_affected: Some(3),
                elapsed: Duration::ZERO,
                read_only: true,
            },
            1,
        )
    }

    #[test]
    fn sorts_numbers_numerically_with_nulls_last() {
        let mut g = grid();
        g.sort = Some((0, true));
        g.refresh_view();
        assert_eq!(g.view, [1, 0, 2]);
        g.sort = Some((0, false));
        g.refresh_view();
        assert_eq!(g.view, [2, 0, 1]);
    }

    #[test]
    fn filter_is_case_insensitive_across_columns() {
        let mut g = grid();
        g.filter = "APP".into();
        g.refresh_view();
        assert_eq!(g.view, [0]);
        g.filter = "9".into();
        g.refresh_view();
        assert_eq!(g.view, [1]);
        g.filter.clear();
        g.refresh_view();
        assert_eq!(g.visible_count(), 3);
    }

    #[test]
    fn display_text_is_single_line() {
        assert_eq!(display_text("a\nb\r\nc"), "a↵b↵c");
        let long = "x".repeat(CELL_DISPLAY_CHARS + 5);
        assert!(display_text(&long).ends_with('…'));
    }
}
