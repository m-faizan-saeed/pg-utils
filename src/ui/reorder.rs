//! Drag-and-drop column list.
//!
//! Built on egui's drag-and-drop payload API: every row is a drag source
//! carrying its current position; while a payload is in flight, the insertion
//! point under the pointer is drawn as a line and applied on release. Rows
//! also have move buttons for precise / keyboard-free reordering. The drag
//! area of a row stops short of those buttons, so clicking them never starts
//! a drag.

use egui::{
    Align, Color32, CornerRadius, CursorIcon, DragAndDrop, Frame, Id, InnerResponse, LayerId,
    Layout, Margin, Order, RichText, Sense, Stroke, Ui, UiBuilder, Vec2, emath, vec2,
};

use crate::model::{ColumnInfo, ConstraintKind, GeneratedKind, IdentityKind, TableMetadata};

/// Payload carried while a row is dragged.
#[derive(Clone, Copy, Debug)]
struct DraggedRow {
    from: usize,
}

#[derive(Clone, Copy)]
enum RowAction {
    Up,
    Down,
    Top,
    Bottom,
}

/// Move the item at `from` so that it lands *before* the item currently at
/// `insert_before` (`len` = append). Returns whether the order changed.
pub fn move_item(order: &mut Vec<usize>, from: usize, insert_before: usize) -> bool {
    let len = order.len();
    if from >= len {
        return false;
    }
    let insert_before = insert_before.min(len);
    if insert_before == from || insert_before == from + 1 {
        return false;
    }
    let item = order.remove(from);
    let to = if insert_before > from {
        insert_before - 1
    } else {
        insert_before
    };
    order.insert(to, item);
    true
}

/// Draw the list; returns `true` when `order` changed.
pub fn column_list(ui: &mut Ui, meta: &TableMetadata, order: &mut Vec<usize>) -> bool {
    let ctx = ui.ctx().clone();
    let n = order.len();
    let mut rects = Vec::with_capacity(n);
    let mut action: Option<(usize, usize)> = None;
    let spacing = ui.spacing().item_spacing.y;

    for (pos, &col_idx) in order.iter().enumerate() {
        let col = &meta.columns[col_idx];
        let id = Id::unique(("reorder-row", &meta.schema, &meta.name, col_idx));
        let dragged = ctx.is_being_dragged(id);

        let inner = drag_source(ui, id, DraggedRow { from: pos }, |ui| {
            row(ui, meta, col, pos, col_idx, n, dragged)
        });
        let rect = inner.response.rect;
        if dragged {
            // Ghost of the row's old slot while its contents follow the cursor.
            ui.painter().rect(
                rect,
                CornerRadius::same(4),
                ui.visuals().faint_bg_color,
                Stroke::new(1.0, ui.visuals().weak_text_color()),
                egui::StrokeKind::Inside,
            );
        }
        if let Some(a) = inner.inner {
            action = Some(match a {
                RowAction::Up => (pos, pos.saturating_sub(1)),
                RowAction::Down => (pos, pos + 2),
                RowAction::Top => (pos, 0),
                RowAction::Bottom => (pos, n),
            });
        }
        rects.push(rect);
    }

    if let (Some(payload), Some(pointer), Some(first), Some(last)) = (
        DragAndDrop::payload::<DraggedRow>(&ctx),
        ctx.pointer_interact_pos(),
        rects.first(),
        rects.last(),
    ) {
        let list = first.union(*last);
        let insert_at = rects
            .iter()
            .position(|r| pointer.y < r.center().y)
            .unwrap_or(n);
        let y = if insert_at < n {
            rects[insert_at].top() - spacing / 2.0
        } else {
            last.bottom() + spacing / 2.0
        };
        let over_list = pointer.x >= list.left() - 40.0 && pointer.x <= list.right() + 40.0;
        let is_noop = insert_at == payload.from || insert_at == payload.from + 1;
        if over_list && !is_noop {
            let accent = ui.visuals().selection.stroke.color;
            ui.painter().line_segment(
                [egui::pos2(list.left(), y), egui::pos2(list.right(), y)],
                Stroke::new(3.0, accent),
            );
            ui.painter()
                .circle_filled(egui::pos2(list.left(), y), 4.0, accent);
        }
        if ctx.input(|i| i.pointer.any_released()) {
            if over_list {
                action = Some((payload.from, insert_at));
            }
            DragAndDrop::clear_payload(&ctx);
        }

        // Auto-scroll when dragging near the edges of the scroll area.
        let clip = ui.clip_rect();
        let edge = 48.0;
        if pointer.y < clip.top() + edge {
            ui.scroll_with_delta(vec2(0.0, 10.0));
            ctx.request_repaint();
        } else if pointer.y > clip.bottom() - edge {
            ui.scroll_with_delta(vec2(0.0, -10.0));
            ctx.request_repaint();
        }
    }

    match action {
        Some((from, insert_before)) => move_item(order, from, insert_before),
        None => false,
    }
}

/// Like [`Ui::dnd_drag_source`], but the contents report the x coordinate
/// where their own interactive widgets begin, and only the part of the row
/// left of it senses drags. `dnd_drag_source` puts a drag sense over the
/// whole row on top of its contents, which swallows clicks on buttons.
fn drag_source<P: Send + Sync + 'static, R>(
    ui: &mut Ui,
    id: Id,
    payload: P,
    add_contents: impl FnOnce(&mut Ui) -> (R, f32),
) -> InnerResponse<R> {
    if ui.ctx().is_being_dragged(id) {
        DragAndDrop::set_payload(ui.ctx(), payload);
        // Paint the row on a tooltip layer that follows the pointer.
        let layer_id = LayerId::new(Order::Tooltip, id);
        let InnerResponse { inner, response } =
            ui.scope_builder(UiBuilder::new().layer_id(layer_id), add_contents);
        if let Some(pointer) = ui.ctx().pointer_interact_pos() {
            let delta = pointer - response.rect.center();
            ui.ctx()
                .transform_layer_shapes(layer_id, emath::TSTransform::from_translation(delta));
        }
        InnerResponse::new(inner.0, response)
    } else {
        let InnerResponse { inner, response } = ui.scope(add_contents);
        let (inner, grab_right) = inner;
        let mut grab = response.rect;
        grab.max.x = grab_right.clamp(grab.min.x, grab.max.x);
        let drag = ui
            .interact(grab, id, Sense::drag())
            .on_hover_cursor(CursorIcon::Grab);
        InnerResponse::new(inner, drag | response)
    }
}

/// Draws one row; returns the clicked move button (if any) and the x
/// coordinate where the move buttons start.
fn row(
    ui: &mut Ui,
    meta: &TableMetadata,
    col: &ColumnInfo,
    pos: usize,
    col_idx: usize,
    n: usize,
    dragged: bool,
) -> (Option<RowAction>, f32) {
    let visuals = ui.visuals().clone();
    let moved = pos != col_idx;
    let accent = visuals.selection.stroke.color;
    let fill = if dragged {
        visuals.extreme_bg_color
    } else if moved {
        visuals.selection.bg_fill.gamma_multiply(0.35)
    } else {
        visuals.faint_bg_color
    };
    let stroke = if moved {
        Stroke::new(1.0, accent.gamma_multiply(0.7))
    } else {
        Stroke::new(1.0, visuals.widgets.noninteractive.bg_stroke.color)
    };

    let mut action = None;
    let mut buttons_left = f32::INFINITY;
    Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(8, 5))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("☰")
                        .size(16.0)
                        .color(visuals.weak_text_color()),
                )
                .on_hover_text("Drag to reorder");

                let position =
                    RichText::new(format!("#{:<2} → #{:<2}", col_idx + 1, pos + 1)).monospace();
                let position = if moved {
                    position.color(accent).strong()
                } else {
                    position.weak()
                };
                ui.label(position).on_hover_text(format!(
                    "Original position {} (attnum {}), new position {}",
                    col_idx + 1,
                    col.attnum,
                    pos + 1
                ));

                let name = ui.label(RichText::new(&col.name).strong());
                if let Some(c) = &col.comment {
                    name.on_hover_text(c);
                }
                ui.label(
                    RichText::new(&col.data_type)
                        .monospace()
                        .color(visuals.weak_text_color()),
                );
                badges(ui, meta, col);

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    let small = |ui: &mut Ui, text: &str, enabled: bool, tip: &str| {
                        ui.add_enabled(
                            enabled,
                            egui::Button::new(text).small().min_size(Vec2::splat(18.0)),
                        )
                        .on_hover_text(tip)
                        .clicked()
                    };
                    if small(ui, "⏬", pos + 1 < n, "Move to bottom") {
                        action = Some(RowAction::Bottom);
                    }
                    if small(ui, "⏷", pos + 1 < n, "Move down") {
                        action = Some(RowAction::Down);
                    }
                    if small(ui, "⏶", pos > 0, "Move up") {
                        action = Some(RowAction::Up);
                    }
                    if small(ui, "⏫", pos > 0, "Move to top") {
                        action = Some(RowAction::Top);
                    }
                    // Leave a small gap so a near miss doesn't start a drag.
                    buttons_left = ui.min_rect().left() - 4.0;
                });
            });
        });
    (action, buttons_left)
}

fn badge(ui: &mut Ui, text: &str, color: Color32, tooltip: impl Into<String>) {
    let dark = ui.visuals().dark_mode;
    let (bg, fg) = if dark {
        (color.gamma_multiply(0.25), color)
    } else {
        // `gamma_multiply` only fades a colour; on a light background the
        // text needs to be genuinely darker to stay readable.
        let darken = |c: u8| (f32::from(c) * 0.5) as u8;
        (
            color.gamma_multiply(0.18),
            Color32::from_rgb(darken(color.r()), darken(color.g()), darken(color.b())),
        )
    };
    let tooltip = tooltip.into();
    let r = Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0, color.gamma_multiply(0.6)))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(4, 1))
        .show(ui, |ui| {
            ui.label(RichText::new(text).small().strong().color(fg));
        })
        .response
        .interact(Sense::hover());
    if !tooltip.is_empty() {
        r.on_hover_text(tooltip);
    }
}

fn badges(ui: &mut Ui, meta: &TableMetadata, col: &ColumnInfo) {
    ui.spacing_mut().item_spacing.x = 4.0;
    let is_pk = meta.column_in_constraint(&col.name, ConstraintKind::PrimaryKey);
    if is_pk {
        badge(ui, "PK", Color32::from_rgb(0xe0, 0xb0, 0x30), "Primary key");
    }
    let fks: Vec<_> = meta
        .constraints
        .iter()
        .filter(|c| c.kind == ConstraintKind::ForeignKey && c.columns.contains(&col.name))
        .map(|c| format!("{}: {}", c.name, c.definition))
        .collect();
    if !fks.is_empty() {
        badge(
            ui,
            "FK",
            Color32::from_rgb(0x4a, 0x90, 0xe2),
            fks.join("\n"),
        );
    }
    if !is_pk && meta.column_in_constraint(&col.name, ConstraintKind::Unique) {
        badge(
            ui,
            "UNIQUE",
            Color32::from_rgb(0xa0, 0x70, 0xe0),
            "Part of a UNIQUE constraint",
        );
    }
    if col.not_null && !is_pk {
        let tip = col
            .not_null_constraint
            .as_ref()
            .map(|c| format!("constraint {}", c.name))
            .unwrap_or_default();
        badge(ui, "NOT NULL", Color32::from_rgb(0x90, 0x90, 0x90), tip);
    }
    if let Some(identity) = col.identity {
        let kind = match identity {
            IdentityKind::Always => "GENERATED ALWAYS AS IDENTITY",
            IdentityKind::ByDefault => "GENERATED BY DEFAULT AS IDENTITY",
        };
        badge(ui, "IDENTITY", Color32::from_rgb(0x20, 0xb0, 0xa0), kind);
    }
    if let Some(def) = &col.default_expr {
        badge(
            ui,
            "DEFAULT",
            Color32::from_rgb(0x50, 0xb0, 0x50),
            def.clone(),
        );
    }
    if let Some(g) = &col.generated {
        let kind = match g.kind {
            GeneratedKind::Stored => "STORED",
            GeneratedKind::Virtual => "VIRTUAL",
        };
        badge(
            ui,
            "GENERATED",
            Color32::from_rgb(0xe0, 0x80, 0x30),
            format!("GENERATED ALWAYS AS ({}) {kind}", g.expression),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{column_list, move_item};
    use crate::model::{ColumnInfo, TableMetadata};
    use egui::{Event, Id, PointerButton, Pos2, RawInput, Rect, pos2, vec2};

    #[test]
    fn move_down_and_up() {
        let mut v = vec![0, 1, 2, 3];
        assert!(move_item(&mut v, 0, 3)); // before index 3
        assert_eq!(v, [1, 2, 0, 3]);
        assert!(move_item(&mut v, 3, 0));
        assert_eq!(v, [3, 1, 2, 0]);
    }

    #[test]
    fn append_and_noops() {
        let mut v = vec![0, 1, 2];
        assert!(move_item(&mut v, 0, 3));
        assert_eq!(v, [1, 2, 0]);
        assert!(!move_item(&mut v, 1, 1));
        assert!(!move_item(&mut v, 1, 2));
        assert!(!move_item(&mut v, 9, 0));
        assert!(!move_item(&mut v, 2, 99)); // clamped to "append": last item stays
        assert_eq!(v, [1, 2, 0]);
    }

    /// Headless harness: renders the list frame by frame with synthetic
    /// pointer events and returns the resulting order.
    struct Harness {
        ctx: egui::Context,
        meta: TableMetadata,
        order: Vec<usize>,
        /// Right edge of the list's `Ui`.
        right: f32,
    }

    impl Harness {
        fn new() -> Self {
            let mut meta = TableMetadata::empty("public", "t");
            meta.columns = ["a", "b", "c", "d"]
                .iter()
                .zip(1..)
                .map(|(n, i)| ColumnInfo::simple(i, n, "integer"))
                .collect();
            let ctx = egui::Context::default();
            super::super::configure_fonts(&ctx);
            let mut h = Self {
                ctx,
                meta,
                order: vec![0, 1, 2, 3],
                right: 0.0,
            };
            h.frame(vec![]);
            h.frame(vec![]);
            h
        }

        fn frame(&mut self, events: Vec<Event>) {
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(900.0, 400.0))),
                events,
                ..Default::default()
            };
            let (meta, order, right) = (&self.meta, &mut self.order, &mut self.right);
            let mut out = self.ctx.run_ui(input, |ui| {
                *right = ui.max_rect().right();
                column_list(ui, meta, order);
            });
            out.textures_delta.clear();
        }

        /// Drag (grab) rect of the row showing original column `col_idx`;
        /// the move buttons start 4 px right of it.
        fn row_rect(&self, col_idx: usize) -> Rect {
            let id = Id::unique(("reorder-row", "public", "t", col_idx));
            self.ctx.read_response(id).expect("row rendered").rect
        }

        fn press(&mut self, at: Pos2, pressed: bool) {
            self.frame(vec![
                Event::PointerMoved(at),
                Event::PointerButton {
                    pos: at,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                },
            ]);
        }

        fn click(&mut self, at: Pos2) {
            self.frame(vec![Event::PointerMoved(at)]);
            self.press(at, true);
            self.press(at, false);
            // Two passes so `read_response` reflects the new order.
            self.frame(vec![]);
            self.frame(vec![]);
        }
    }

    #[test]
    fn move_buttons_click_instead_of_dragging() {
        let mut h = Harness::new();
        // Buttons left to right: top, up, down, bottom, 2 px apart, between
        // the grab area (+4 px gap) and the row frame's margin + stroke (9 px).
        let right = h.right - 9.0;
        let button = |r: Rect, i: f32| {
            let left = r.right() + 4.0;
            let w = (right - left - 3.0 * 2.0) / 4.0;
            pos2(left + (w + 2.0) * i + w / 2.0, r.center().y)
        };
        let r = h.row_rect(0);
        h.click(button(r, 3.0));
        assert_eq!(h.order, [1, 2, 3, 0], "move-to-bottom button must click");
        assert!(h.ctx.dragged_id().is_none());

        let r = h.row_rect(0);
        h.click(button(r, 1.0));
        assert_eq!(h.order, [1, 2, 0, 3], "move-up button must click");
    }

    #[test]
    fn dragging_a_row_by_its_body_reorders() {
        let mut h = Harness::new();
        let from = h.row_rect(3);
        let to = h.row_rect(0);
        let start = pos2(from.left() + 12.0, from.center().y);
        h.frame(vec![Event::PointerMoved(start)]);
        h.press(start, true);
        // Move in steps so egui recognises a drag, ending above row 0's centre.
        let end = pos2(start.x, to.top() + 2.0);
        for i in 1..=8 {
            let p = start + (end - start) * (i as f32 / 8.0);
            h.frame(vec![Event::PointerMoved(p)]);
        }
        h.press(end, false);
        h.frame(vec![]);
        assert_eq!(h.order, [3, 0, 1, 2]);
    }
}
