//! Small transient notifications in the bottom-right corner.

use std::time::{Duration, Instant};

use egui::{Align2, Color32, CornerRadius, Frame, Margin, RichText, Stroke};

const LIFETIME: Duration = Duration::from_millis(2600);
const MAX_VISIBLE: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Success,
    Info,
    Error,
}

struct Toast {
    kind: ToastKind,
    text: String,
    shown_at: Instant,
}

#[derive(Default)]
pub struct Toasts {
    items: Vec<Toast>,
}

impl Toasts {
    pub fn push(&mut self, kind: ToastKind, text: impl Into<String>) {
        self.items.push(Toast {
            kind,
            text: text.into(),
            shown_at: Instant::now(),
        });
        if self.items.len() > MAX_VISIBLE {
            self.items.remove(0);
        }
    }

    pub fn success(&mut self, text: impl Into<String>) {
        self.push(ToastKind::Success, text);
    }

    pub fn info(&mut self, text: impl Into<String>) {
        self.push(ToastKind::Info, text);
    }

    pub fn error(&mut self, text: impl Into<String>) {
        self.push(ToastKind::Error, text);
    }

    pub fn show(&mut self, ctx: &egui::Context) {
        self.items.retain(|t| t.shown_at.elapsed() < LIFETIME);
        if self.items.is_empty() {
            return;
        }
        egui::Area::new(egui::Id::unique("toasts"))
            .order(egui::Order::Tooltip)
            .anchor(Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -40.0))
            .interactable(false)
            .show(ctx, |ui| {
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Max), |ui| {
                    for t in self.items.iter().rev() {
                        let (icon, color) = match t.kind {
                            ToastKind::Success => ("✔", Color32::from_rgb(0x40, 0xb0, 0x60)),
                            ToastKind::Info => ("ℹ", Color32::from_rgb(0x50, 0x90, 0xd0)),
                            ToastKind::Error => ("✖", Color32::from_rgb(0xe0, 0x50, 0x50)),
                        };
                        // Fade out during the last 400 ms.
                        let left = LIFETIME.saturating_sub(t.shown_at.elapsed()).as_secs_f32();
                        let alpha = (left / 0.4).clamp(0.0, 1.0);
                        Frame::popup(ui.style())
                            .stroke(Stroke::new(1.0, color.gamma_multiply(alpha)))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::symmetric(10, 6))
                            .multiply_with_opacity(alpha)
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(icon).color(color).strong());
                                    ui.label(&t.text);
                                });
                            });
                        ui.add_space(6.0);
                    }
                });
            });
        ctx.request_repaint_after(Duration::from_millis(100));
    }
}
