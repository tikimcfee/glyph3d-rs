//! Reusable Fleet panel widgets: pills, buttons, offer buttons, banners, and confirm box.

use crate::panels::theme::BTN_ON_BG;

use super::super::{AMBER, BORDER, BRIGHT, ERR_RED, TEXT};
use super::logic::{clean_line, PendingConfirm, LIST_ROW_H};
use super::state::{AMBER_BG, RED_BG};
use crate::panels::text::{wrap_width, WrapText};

/// A Fleet list row's padding around its text.
const ROW_PAD: egui::Vec2 = egui::vec2(6.0, 3.0);

/// The width a Fleet list row's text wraps at: the row less its padding.
pub(super) fn row_text_w(row_w: f32) -> f32 {
    wrap_width(row_w - 2.0 * ROW_PAD.x)
}

/// A Fleet list row's height: its text wrapped at `text_w`, padded, and never under one
/// [`LIST_ROW_H`] line.
pub(super) fn row_height(ui: &egui::Ui, text: &WrapText, text_w: f32) -> f32 {
    (text.height(ui, text_w) + 2.0 * ROW_PAD.y).max(LIST_ROW_H)
}

/// One Fleet list row of `height` ([`row_height`]): a box (`bg`; none when transparent)
/// with `text` wrapped inside, a single line centred. (Records are cards; a row is a line
/// between them, such as a host's header.)
pub(super) fn draw_list_row(
    ui: &mut egui::Ui,
    row_w: f32,
    height: f32,
    text: &WrapText,
    bg: egui::Color32,
) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(row_w, height), egui::Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let content = rect.shrink2(ROW_PAD);
    if bg != egui::Color32::TRANSPARENT {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(4), bg);
    }
    let galley = text.galley(ui, row_text_w(row_w));
    let y = if galley.size().y <= content.height() && height <= LIST_ROW_H {
        content.center().y - galley.size().y * 0.5
    } else {
        content.min.y
    };
    ui.painter().with_clip_rect(rect).galley(
        egui::pos2(content.min.x, y),
        galley,
        egui::Color32::PLACEHOLDER,
    );
}

pub(super) fn small_button(
    ui: &mut egui::Ui,
    label: &str,
    fg: egui::Color32,
    bg: egui::Color32,
) -> bool {
    // A button shows its whole label (host names head the Data and Usage tabs).
    let clean = clean_line(label);
    ui.add(
        egui::Button::new(
            egui::RichText::new(clean)
                .font(egui::FontId::proportional(11.0))
                .color(fg),
        )
        .fill(bg)
        .stroke(egui::Stroke::new(1.0, BORDER))
        .corner_radius(egui::CornerRadius::same(4)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
    .clicked()
}

pub(super) fn draw_banner(
    ui: &mut egui::Ui,
    width: f32,
    text: &str,
    fg: egui::Color32,
    bg: egui::Color32,
) {
    egui::Frame::NONE
        .fill(bg)
        .inner_margin(egui::Margin::symmetric(10, 5))
        .show(ui, |ui| {
            ui.set_width((width - 20.0).max(80.0));
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
            ui.label(
                egui::RichText::new(text)
                    .font(egui::FontId::proportional(11.0))
                    .color(fg),
            );
        });
}

/// Draws `confirm`; `Some(true)` when its yes button ran the verb this frame, `Some(false)` when
/// it was dismissed, `None` while it waits.
pub(super) fn draw_confirm_box(
    ui: &mut egui::Ui,
    width: f32,
    confirm: &PendingConfirm,
    slot: &mut Option<PendingConfirm>,
    out: &mut Vec<String>,
) -> Option<bool> {
    let mut answered = None;
    let (accent, bg) = if confirm.danger {
        (ERR_RED, RED_BG)
    } else {
        (AMBER, AMBER_BG)
    };
    egui::Frame::NONE
        .fill(bg)
        .stroke(egui::Stroke::new(1.0, accent))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width((width - 20.0).max(80.0));
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
            ui.label(
                egui::RichText::new(&confirm.title)
                    .font(egui::FontId::proportional(11.5))
                    .strong()
                    .color(accent),
            );
            ui.label(
                egui::RichText::new(&confirm.body)
                    .font(egui::FontId::proportional(10.5))
                    .color(TEXT),
            );
            ui.horizontal(|ui| {
                if small_button(ui, &confirm.yes_label, BRIGHT, accent) {
                    out.push(confirm.verb.clone());
                    *slot = None;
                    answered = Some(true);
                }
                if small_button(ui, "Cancel", TEXT, BTN_ON_BG) {
                    *slot = None;
                    answered = Some(false);
                }
            });
        });
    answered
}
