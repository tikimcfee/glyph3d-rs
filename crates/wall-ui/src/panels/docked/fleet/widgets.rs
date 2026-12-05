//! Reusable Fleet panel widgets: pills, buttons, offer buttons, banners, and confirm box.

use wall_core::fleet::OfferState;

use crate::panels::theme::BTN_ON_BG;

use super::super::{AMBER, BORDER, BRIGHT, ERR_RED, MUTED, NOTICE_BG, TEXT};
use super::logic::{clean_line, clean_single_line, clean_text, PendingConfirm, LIST_ROW_H};
use super::state::{AMBER_BG, RED_BG};
use crate::panels::text::{wrap_width, WrapText};

/// A Fleet list row's padding around its text.
const ROW_PAD: egui::Vec2 = egui::vec2(6.0, 3.0);

/// Room kept at a row's top right for its button (`Track`, `Resolve`), when it has one.
pub(super) const ROW_BUTTON_W: f32 = 74.0;

/// The width a Fleet list row's text wraps at: the row less its padding and its button.
pub(super) fn row_text_w(row_w: f32, has_button: bool) -> f32 {
    let button = if has_button { ROW_BUTTON_W + 6.0 } else { 0.0 };
    wrap_width(row_w - 2.0 * ROW_PAD.x - button)
}

/// A Fleet list row's height: its text wrapped at `text_w`, padded, and never under one
/// [`LIST_ROW_H`] line.
pub(super) fn row_height(ui: &egui::Ui, text: &WrapText, text_w: f32) -> f32 {
    (text.height(ui, text_w) + 2.0 * ROW_PAD.y).max(LIST_ROW_H)
}

/// What [`draw_list_row`] laid out: the row's response (its whole wrapped height) and the
/// rect its button goes in, at the top right, when it has one.
pub(super) struct ListRow {
    pub(super) response: egui::Response,
    pub(super) button_rect: Option<egui::Rect>,
}

/// One Fleet list row of `height` ([`row_height`]): a framed box (`bg`, `stroke`; none when
/// transparent) with `text` wrapped inside, a single line centred as before.
#[expect(
    clippy::too_many_arguments,
    reason = "a row's box, text, sense and button room are all the caller's"
)]
pub(super) fn draw_list_row(
    ui: &mut egui::Ui,
    row_w: f32,
    height: f32,
    text: &WrapText,
    has_button: bool,
    sense: egui::Sense,
    bg: egui::Color32,
    stroke: egui::Color32,
) -> ListRow {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(row_w, height), sense);
    let content = rect.shrink2(ROW_PAD);
    let button_rect = has_button.then(|| {
        egui::Rect::from_min_size(
            egui::pos2(content.max.x - ROW_BUTTON_W, content.min.y),
            egui::vec2(ROW_BUTTON_W, LIST_ROW_H - 2.0 * ROW_PAD.y),
        )
    });
    if ui.is_rect_visible(rect) {
        if bg != egui::Color32::TRANSPARENT || stroke != egui::Color32::TRANSPARENT {
            ui.painter().rect(
                rect,
                egui::CornerRadius::same(4),
                bg,
                egui::Stroke::new(1.0, stroke),
                egui::StrokeKind::Inside,
            );
        }
        let galley = text.galley(ui, row_text_w(row_w, has_button));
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
    ListRow {
        response,
        button_rect,
    }
}

pub(super) fn draw_pill(ui: &mut egui::Ui, text: &str, fg: egui::Color32, bg: egui::Color32) {
    let pad = egui::vec2(10.0, 2.0);
    // Structural: a pill is a one-line chip. It elides only past the room it has, with the
    // whole text on hover (a list row's pills wrap with its text instead: `WrapText::pill`).
    let text = WrapText::new()
        .mono(clean_line(text), 10.0, fg)
        .structural();
    let galley = text.galley(ui, ui.available_width() - pad.x);
    let (rect, response) = ui.allocate_exact_size(galley.size() + pad, egui::Sense::hover());
    if galley.elided {
        response.on_hover_text(text.text());
    }
    if ui.is_rect_visible(rect) {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(3), bg);
        ui.painter().galley(
            egui::pos2(rect.min.x + 5.0, rect.center().y - galley.size().y * 0.5),
            galley,
            fg,
        );
    }
}

/// A row's button, drawn in the room [`draw_list_row`] kept for it; whether it was clicked.
pub(super) fn row_button(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    label: &str,
    fg: egui::Color32,
    bg: egui::Color32,
    enabled: bool,
) -> bool {
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    child
        .add_enabled(
            enabled,
            egui::Button::new(
                egui::RichText::new(label)
                    .font(egui::FontId::monospace(10.5))
                    .color(if enabled { fg } else { MUTED }),
            )
            .fill(bg)
            .stroke(egui::Stroke::new(1.0, BORDER))
            .corner_radius(egui::CornerRadius::same(4)),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

pub(super) fn small_button(
    ui: &mut egui::Ui,
    label: &str,
    fg: egui::Color32,
    bg: egui::Color32,
) -> bool {
    // Structural: a button's label is one line (the labels are short verbs).
    let clean = clean_single_line(label, 48);
    ui.add(
        egui::Button::new(
            egui::RichText::new(clean)
                .font(egui::FontId::monospace(11.0))
                .color(fg),
        )
        .fill(bg)
        .stroke(egui::Stroke::new(1.0, BORDER))
        .corner_radius(egui::CornerRadius::same(4)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
    .clicked()
}

pub(super) fn offer_button(
    ui: &mut egui::Ui,
    label: &str,
    offer: &OfferState,
    fg: egui::Color32,
    bg: egui::Color32,
) -> bool {
    let btn = egui::Button::new(
        egui::RichText::new(label)
            .font(egui::FontId::monospace(11.0))
            .color(if offer.ready { fg } else { MUTED }),
    )
    .fill(if offer.ready { bg } else { NOTICE_BG })
    .stroke(egui::Stroke::new(
        1.0,
        if offer.ready { fg } else { BORDER },
    ))
    .corner_radius(egui::CornerRadius::same(4));
    let resp = ui.add_enabled(offer.ready, btn);
    let resp = if !offer.why_off.is_empty() {
        let tip = clean_text(&offer.why_off);
        resp.on_disabled_hover_text(tip.clone()).on_hover_text(tip)
    } else {
        resp
    };
    offer.ready && resp.clicked()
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
                    .font(egui::FontId::monospace(11.0))
                    .color(fg),
            );
        });
}

pub(super) fn draw_confirm_box(
    ui: &mut egui::Ui,
    width: f32,
    confirm: &PendingConfirm,
    slot: &mut Option<PendingConfirm>,
    out: &mut Vec<String>,
) {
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
                    .font(egui::FontId::monospace(11.5))
                    .strong()
                    .color(accent),
            );
            ui.label(
                egui::RichText::new(&confirm.body)
                    .font(egui::FontId::monospace(10.5))
                    .color(TEXT),
            );
            ui.horizontal(|ui| {
                if small_button(ui, &confirm.yes_label, BRIGHT, accent) {
                    out.push(confirm.verb.clone());
                    *slot = None;
                }
                if small_button(ui, "Cancel", TEXT, BTN_ON_BG) {
                    *slot = None;
                }
            });
        });
}
