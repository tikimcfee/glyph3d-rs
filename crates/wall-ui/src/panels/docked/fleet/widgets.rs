//! Reusable Fleet panel widgets: pills, buttons, offer buttons, banners, confirm box, and bars.

use wall_core::fleet::OfferState;

use super::super::{
    AMBER, BAR_TRACK_BG, BORDER, BRIGHT, BTN_ON_BG, ERR_RED, MUTED, NOTICE_BG, TEXT,
};
use super::logic::{clean_single_line, clean_text, PendingConfirm};
use super::state::{AMBER_BG, RED_BG};

pub(super) fn draw_pill(ui: &mut egui::Ui, text: &str, fg: egui::Color32, bg: egui::Color32) {
    let clean = clean_single_line(text, 48);
    let galley = ui
        .painter()
        .layout_no_wrap(clean, egui::FontId::monospace(10.0), fg);
    let pad = egui::vec2(10.0, 2.0);
    let (rect, _) = ui.allocate_exact_size(galley.size() + pad, egui::Sense::hover());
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

pub(super) fn small_button(
    ui: &mut egui::Ui,
    label: &str,
    fg: egui::Color32,
    bg: egui::Color32,
) -> bool {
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

pub(super) fn draw_progress_bar(
    ui: &mut egui::Ui,
    width: f32,
    fraction: f32,
    color: egui::Color32,
) {
    let clamped = fraction.clamp(0.0, 1.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 5.0), egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect_filled(rect, egui::CornerRadius::same(2), BAR_TRACK_BG);
        if clamped > 0.0 {
            let fill = egui::Rect::from_min_size(
                rect.min,
                egui::vec2((rect.width() * clamped).max(2.0), rect.height()),
            );
            p.rect_filled(fill, egui::CornerRadius::same(2), color);
        }
    }
}
