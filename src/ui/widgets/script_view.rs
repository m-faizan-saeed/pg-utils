//! A read-only, syntax-highlighted SQL script with a size cap.

use egui::text::LayoutJob;
use egui::{CornerRadius, FontId, Frame, Margin, RichText, ScrollArea, TextEdit, Ui};

use crate::ui::highlight::highlight_sql;
use crate::ui::tabs::AMBER;

/// Larger scripts are shown truncated (Copy / Save still use all of it).
pub const MAX_SCRIPT_SHOWN: usize = 400 * 1024;

pub struct ScriptView {
    text: String,
    /// Highlighting for (dark mode).
    highlighted: Option<(bool, LayoutJob)>,
}

impl ScriptView {
    pub fn new(text: String) -> Self {
        Self {
            text,
            highlighted: None,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    fn shown(&self) -> &str {
        if self.text.len() <= MAX_SCRIPT_SHOWN {
            return &self.text;
        }
        let mut end = MAX_SCRIPT_SHOWN;
        while !self.text.is_char_boundary(end) {
            end -= 1;
        }
        &self.text[..end]
    }

    pub fn show(&mut self, ui: &mut Ui, id: egui::Id) {
        if self.text.len() > MAX_SCRIPT_SHOWN {
            ui.label(
                RichText::new(format!(
                    "Showing the first {} KB of {} KB: copy or save the script for all of it.",
                    MAX_SCRIPT_SHOWN / 1024,
                    self.text.len() / 1024
                ))
                .small()
                .color(AMBER),
            );
        }
        let dark = ui.visuals().dark_mode;
        if self.highlighted.as_ref().map(|(d, _)| *d) != Some(dark) {
            let job = highlight_sql(self.shown(), FontId::monospace(12.5), dark);
            self.highlighted = Some((dark, job));
        }
        let job = self
            .highlighted
            .as_ref()
            .map(|(_, j)| j.clone())
            .unwrap_or_default();
        let mut layouter = |ui: &Ui, _text: &dyn egui::TextBuffer, _wrap: f32| {
            let mut job = job.clone();
            job.wrap.max_width = f32::INFINITY;
            ui.ctx().fonts_mut(|f| f.layout_job(job))
        };
        let shown = self.shown();
        Frame::new()
            .fill(ui.visuals().extreme_bg_color)
            .corner_radius(CornerRadius::same(4))
            .inner_margin(Margin::same(4))
            .show(ui, |ui| {
                ScrollArea::both()
                    .id_salt(id)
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
}
