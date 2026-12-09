//! Menu frame, header, separator, plain action, choice-chip, and hold-to-close row widgets.

use std::time::Duration;

use wall_core::menu::{ChoiceOption, MenuItem, SizeEdit};

use crate::panels::theme::BORDER_COLOR;

use super::logic::{
    emit_verb, fit_font_size, ADD_TO_CHIP_W, ADD_TO_WRAP_CHIP_W, CAPTION_INSET, CAPTION_PX,
    CHOICE_SCROLL_MAX_H, MARK_BOX_SIZE, MENU_MAX_WIDTH, MENU_MIN_WIDTH, ROW_MIN_HEIGHT,
};
use super::state::{
    pick_choice_option, set_active_row, ContextMenuState, HoldProgress, HoldSource, ACTIVE_ROW_BG,
    BOX_BG, CAPTION_COLOR, CHIP_ACTIVE_BORDER, CHIP_ON_BG, CHIP_ON_TEXT, CHIP_TEXT_COLOR,
    DETAIL_COLOR, MARK_COLOR, REFUSED_COLOR, SEP_COLOR, TEXT_COLOR,
};
use crate::panels::text::{elide_galley, WrapText};

/// Horizontal inner margin of a menu row (`left: 6` + `right: 10`).
const ROW_MARGIN_X: f32 = 16.0;
/// Maximum content width inside a menu row so no row stretches past `MENU_MAX_WIDTH`.
const ROW_MAX_CONTENT_W: f32 = MENU_MAX_WIDTH - ROW_MARGIN_X;
/// Left indent matching the label column after the mark glyph box and its 6 px gap.
const ROW_LABEL_INDENT: f32 = MARK_BOX_SIZE + 6.0;
/// Horizontal padding inside a choice chip (`symmetric(6, 1)` margin = 12 px).
const CHIP_PAD_X: f32 = 12.0;
/// Horizontal spacing between chips on an inline choice row.
const CHIP_INLINE_GAP: f32 = 2.0;
/// Horizontal spacing between chips on a wrapped choice row.
const CHIP_WRAP_GAP_X: f32 = 4.0;
/// Vertical spacing between wrapped chip rows.
const CHIP_WRAP_GAP_Y: f32 = 3.0;
/// Approximate height of one wrapped chip line (12 px text + 2 px vertical padding + border).
const CHIP_LINE_H: f32 = 18.0;
/// Reserve for egui's vertical scrollbar when a wrapped chip list scrolls.
const SCROLLBAR_RESERVE_X: f32 = 12.0;

/// Paint a pre-elided galley on one structural menu line, returning its allocated rect.
fn paint_structural_galley(ui: &mut egui::Ui, galley: std::sync::Arc<egui::Galley>) -> egui::Rect {
    let (rect, _) = ui.allocate_exact_size(galley.size(), egui::Sense::hover());
    ui.painter()
        .galley(rect.min, galley, egui::Color32::PLACEHOLDER);
    rect
}

/// Partition chip widths into left-to-right lines that each stay within `max_line_w`.
fn wrap_chip_lines(chip_widths: &[f32], max_line_w: f32, gap: f32) -> Vec<Vec<usize>> {
    let mut lines: Vec<Vec<usize>> = Vec::new();
    let mut cur: Vec<usize> = Vec::new();
    let mut cur_w = 0.0f32;
    for (idx, &w) in chip_widths.iter().enumerate() {
        let next_w = if cur.is_empty() { w } else { cur_w + gap + w };
        if !cur.is_empty() && next_w > max_line_w {
            lines.push(std::mem::take(&mut cur));
            cur.push(idx);
            cur_w = w;
        } else {
            cur.push(idx);
            cur_w = next_w;
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

/// The menu's area at `top_left` (`place_menu` flips it away from an edge by its size), kept
/// on the screen by egui too: before the menu was drawn its size is an estimate, and a
/// caption that wraps can make it taller than that estimate.
pub(super) fn menu_area(ctx: &egui::Context, top_left: egui::Pos2) -> egui::Area {
    egui::Area::new(egui::Id::new("wall_context_menu"))
        .fixed_pos(top_left)
        .order(crate::panels::layer::POPUP)
        .constrain(true)
        .constrain_to(ctx.content_rect())
        .interactable(true)
        .fade_in(false)
}

pub(super) fn menu_frame(ui: &egui::Ui) -> egui::Frame {
    egui::Frame::new()
        .fill(BOX_BG)
        .stroke(egui::Stroke::new(1.0, BORDER_COLOR))
        .corner_radius(ui.visuals().window_corner_radius)
        .inner_margin(egui::Margin {
            left: 0,
            right: 0,
            top: 4,
            bottom: 4,
        })
        .shadow(egui::Shadow {
            offset: [0, 8],
            blur: 24,
            spread: 0,
            color: egui::Color32::from_black_alpha(115),
        })
}

/// The menu's caption, wrapped at `menu_w` (the width the menu is placed at: as drawn last
/// frame, or estimated) less its margins, rather than shrinking or cutting.
pub(super) fn draw_caption(ui: &mut egui::Ui, caption: &str, menu_w: f32) {
    egui::Frame::new()
        .inner_margin(egui::Margin {
            left: 26,
            right: 10,
            top: 2,
            bottom: 4,
        })
        .show(ui, |ui| {
            ui.set_min_width(MENU_MIN_WIDTH - 36.0);
            let width = (menu_w.clamp(MENU_MIN_WIDTH, MENU_MAX_WIDTH)) - CAPTION_INSET;
            WrapText::new()
                .sans(caption, CAPTION_PX, CAPTION_COLOR)
                .show(ui, width);
        });
}

pub(super) fn draw_empty_message(ui: &mut egui::Ui, message: &str) {
    egui::Frame::new()
        .inner_margin(egui::Margin {
            left: 26,
            right: 10,
            top: 3,
            bottom: 3,
        })
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(message)
                    .font(egui::FontId::proportional(11.5))
                    .color(DETAIL_COLOR),
            );
        });
}

pub(super) fn draw_separator(ui: &mut egui::Ui) {
    let width = ui.available_width().max(MENU_MIN_WIDTH);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 9.0), egui::Sense::hover());
    let y = rect.center().y;
    ui.painter()
        .hline(rect.x_range(), y, egui::Stroke::new(1.0, SEP_COLOR));
}

pub(super) fn draw_plain_row(
    ui: &mut egui::Ui,
    label: &str,
    detail: Option<&str>,
    mark: Option<(&str, egui::Color32)>,
    is_active: bool,
) -> egui::Response {
    let bg_idx = ui.painter().add(egui::Shape::Noop);
    let detail_galley = detail.map(|detail_text| {
        ui.painter().layout_no_wrap(
            detail_text.to_string(),
            egui::FontId::monospace(10.5),
            DETAIL_COLOR,
        )
    });
    let detail_reserve = detail_galley
        .as_ref()
        .map_or(0.0, |g| g.size().x + 12.0 + 6.0);
    // Structural: a context menu action is one clickable row capped to `MENU_MAX_WIDTH`;
    // long group/terminal names elide with `…` and show the whole label on hover.
    let max_label_w = (ROW_MAX_CONTENT_W - ROW_LABEL_INDENT - detail_reserve).max(48.0);
    let (label_galley, label_cut) = elide_galley(
        ui.painter(),
        label,
        egui::FontId::proportional(12.5),
        TEXT_COLOR,
        max_label_w,
    );
    let needed_w =
        (ROW_LABEL_INDENT + label_galley.size().x + detail_reserve).min(ROW_MAX_CONTENT_W);

    let inner = egui::Frame::new()
        .inner_margin(egui::Margin {
            left: 6,
            right: 10,
            top: 3,
            bottom: 3,
        })
        .show(ui, |ui| {
            let row_w = ui
                .available_width()
                .clamp(MENU_MIN_WIDTH - ROW_MARGIN_X, ROW_MAX_CONTENT_W)
                .max(needed_w);
            ui.set_min_width(row_w);
            ui.set_max_width(ROW_MAX_CONTENT_W);
            ui.set_min_height(ROW_MIN_HEIGHT - 6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let (mark_rect, _) = ui.allocate_exact_size(
                    egui::vec2(MARK_BOX_SIZE, MARK_BOX_SIZE),
                    egui::Sense::hover(),
                );
                if let Some((glyph, color)) = mark {
                    ui.painter().text(
                        mark_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        glyph,
                        egui::FontId::monospace(12.0),
                        color,
                    );
                }
                paint_structural_galley(ui, label_galley);
                if let Some(dg) = detail_galley {
                    ui.add_space(12.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        paint_structural_galley(ui, dg);
                    });
                }
            });
        });

    let full_rect = egui::Rect::from_min_max(
        egui::pos2(ui.min_rect().left(), inner.response.rect.top()),
        egui::pos2(
            inner
                .response
                .rect
                .right()
                .max(ui.min_rect().left() + MENU_MIN_WIDTH),
            inner.response.rect.bottom(),
        ),
    );
    if is_active {
        ui.painter().set(
            bg_idx,
            egui::Shape::rect_filled(full_rect, 0.0, ACTIVE_ROW_BG),
        );
    }
    // `next_auto_id` does not advance the counter: without the skip, the
    // widget after this row (a separator, say) takes the same id, and its
    // rect replaces the row's for hovering and clicks.
    let id = ui.next_auto_id();
    ui.skip_ahead_auto_ids(1);
    let resp = ui.interact(full_rect, id, egui::Sense::click());
    if label_cut {
        resp.on_hover_text(label)
    } else {
        resp
    }
}

struct MeasuredChip {
    galley: std::sync::Arc<egui::Galley>,
    cut: bool,
    width: f32,
}

#[expect(
    clippy::too_many_arguments,
    reason = "choice chip paints one measured option with active/on visuals, hover tooltip, and click routing"
)]
fn draw_choice_chip(
    ui: &mut egui::Ui,
    state: &mut ContextMenuState,
    non_sep: &[&MenuItem],
    row_idx: usize,
    item_id: &str,
    opt_idx: usize,
    opt: &ChoiceOption,
    chip: MeasuredChip,
    is_active: bool,
    options_len: usize,
    edit: Option<&SizeEdit>,
    pointer_moved: bool,
    clicked_chip: &mut bool,
    out: &mut Vec<String>,
) {
    let opt_highlighted =
        is_active && state.active_option.min(options_len.saturating_sub(1)) == opt_idx;
    let chip_fill = if opt.on {
        CHIP_ON_BG
    } else {
        egui::Color32::TRANSPARENT
    };
    let chip_stroke = if opt_highlighted {
        egui::Stroke::new(1.0, CHIP_ACTIVE_BORDER)
    } else {
        egui::Stroke::new(1.0, egui::Color32::TRANSPARENT)
    };
    let chip_inner = egui::Frame::new()
        .fill(chip_fill)
        .stroke(chip_stroke)
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(6, 1))
        .show(ui, |ui| {
            paint_structural_galley(ui, chip.galley);
        });
    let chip_resp = ui.interact(
        chip_inner.response.rect,
        egui::Id::new(("wall_menu_chip", item_id, &opt.id)),
        egui::Sense::click(),
    );
    // This response takes the hover from the label under it, so a cut label's whole text hovers here.
    let chip_resp = if chip.cut {
        chip_resp.on_hover_text(opt.label.as_str())
    } else {
        chip_resp
    };
    state
        .chip_rects
        .insert(format!("{item_id}.{}", opt.id), chip_resp.rect);
    if opt_highlighted && state.scroll_to_active_chip {
        ui.scroll_to_rect(chip_resp.rect, None);
        state.scroll_to_active_chip = false;
    }
    if pointer_moved && chip_resp.hovered() {
        set_active_row(state, non_sep, row_idx);
        state.active_option = opt_idx;
    }
    if chip_resp.clicked() {
        *clicked_chip = true;
        set_active_row(state, non_sep, row_idx);
        state.active_option = opt_idx;
        pick_choice_option(state, row_idx, item_id, opt, edit, out);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "choice row renders label, optional detail, option chips, hover tracking, and custom-size entry"
)]
pub(super) fn draw_choice_row(
    ui: &mut egui::Ui,
    state: &mut ContextMenuState,
    non_sep: &[&MenuItem],
    row_idx: usize,
    item_id: &str,
    label: &str,
    detail: Option<&str>,
    options: &[ChoiceOption],
    edit: Option<&SizeEdit>,
    pointer_moved: bool,
    out: &mut Vec<String>,
) {
    let is_active = state.active_row == Some(row_idx);
    let bg_idx = ui.painter().add(egui::Shape::Noop);
    let mut clicked_chip = false;

    let detail_galley = detail.map(|detail_text| {
        ui.painter().layout_no_wrap(
            detail_text.to_string(),
            egui::FontId::monospace(10.5),
            DETAIL_COLOR,
        )
    });
    let detail_w = detail_galley.as_ref().map_or(0.0, |g| g.size().x + 6.0);
    let max_label_w = (ROW_MAX_CONTENT_W - ROW_LABEL_INDENT - detail_w).max(48.0);
    // Structural: choice row title stays on one line capped to `MENU_MAX_WIDTH`.
    let (label_galley, _) = elide_galley(
        ui.painter(),
        label,
        egui::FontId::proportional(12.5),
        TEXT_COLOR,
        max_label_w,
    );
    let prefix_w = ROW_LABEL_INDENT + label_galley.size().x + detail_w + 10.0;

    // Measure every option chip up front so we know whether the chips fit beside the
    // label on one line or must wrap left-to-right below it (never pushing right-to-left
    // chips past the left edge of the menu).
    let chip_text_cap = if item_id == "add-to" {
        ADD_TO_CHIP_W
    } else {
        (ROW_MAX_CONTENT_W - ROW_LABEL_INDENT - CHIP_PAD_X - SCROLLBAR_RESERVE_X).max(48.0)
    };
    let measure_chips =
        |ui: &egui::Ui, shrink_add_to: bool, cap: f32| -> (Vec<Option<MeasuredChip>>, Vec<f32>) {
            let chips: Vec<Option<MeasuredChip>> = options
                .iter()
                .map(|opt| {
                    // Structural: a choice chip is one line; inline add-to labels shrink
                    // (measured) then elide with `…` at `ADD_TO_CHIP_W`, while wrapped add-to
                    // chips stay at a uniform 12 px and elide at `ADD_TO_WRAP_CHIP_W` (whole
                    // name on hover).
                    let font_px = if shrink_add_to {
                        fit_font_size(ui.painter(), &opt.label, 12.0, 9.0, cap)
                    } else {
                        12.0
                    };
                    let color = if opt.on {
                        CHIP_ON_TEXT
                    } else {
                        CHIP_TEXT_COLOR
                    };
                    let (galley, cut) = elide_galley(
                        ui.painter(),
                        &opt.label,
                        egui::FontId::proportional(font_px),
                        color,
                        cap,
                    );
                    // Frame margin (6 left + 6 right) + 2 px stroke safety.
                    let width = galley.size().x + CHIP_PAD_X + 2.0;
                    Some(MeasuredChip { galley, cut, width })
                })
                .collect();
            let widths: Vec<f32> = chips
                .iter()
                .map(|m| m.as_ref().map_or(0.0, |c| c.width))
                .collect();
            (chips, widths)
        };
    let (mut measured, mut chip_widths) = measure_chips(ui, item_id == "add-to", chip_text_cap);
    let inline_chips_w: f32 = chip_widths.iter().sum::<f32>()
        + CHIP_INLINE_GAP * (options.len().saturating_sub(1) as f32);
    let fits_inline = prefix_w + inline_chips_w <= ROW_MAX_CONTENT_W;
    if !fits_inline && item_id == "add-to" {
        (measured, chip_widths) = measure_chips(ui, false, ADD_TO_WRAP_CHIP_W);
    }

    // The row senses its click BELOW its chips (`UiBuilder::sense`): egui gives a
    // press to the last widget registered under it, and until 2026-11-28 the row
    // was registered after its chips, so it took every chip's hover and click and
    // a click on a chip picked whichever option was highlighted already (the owner:
    // the group menu's items could not be clicked).
    let scope = ui.scope_builder(
        egui::UiBuilder::new()
            .id_salt(("wall_menu_choice_row", item_id))
            .sense(egui::Sense::click()),
        |ui| {
            egui::Frame::new()
                .inner_margin(egui::Margin {
                    left: 6,
                    right: 10,
                    top: 3,
                    bottom: 3,
                })
                .show(ui, |ui| {
                    ui.set_max_width(ROW_MAX_CONTENT_W);
                    ui.set_min_height(ROW_MIN_HEIGHT - 6.0);
                    if fits_inline {
                        let row_w = ui
                            .available_width()
                            .clamp(MENU_MIN_WIDTH - ROW_MARGIN_X, ROW_MAX_CONTENT_W)
                            .max((prefix_w + inline_chips_w).min(ROW_MAX_CONTENT_W));
                        ui.set_min_width(row_w);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.allocate_exact_size(
                                egui::vec2(MARK_BOX_SIZE, MARK_BOX_SIZE),
                                egui::Sense::hover(),
                            );
                            paint_structural_galley(ui, label_galley);
                            if let Some(dg) = detail_galley {
                                paint_structural_galley(ui, dg);
                            }
                            ui.add_space(10.0);
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = CHIP_INLINE_GAP;
                                    for opt_idx in (0..options.len()).rev() {
                                        let chip = measured[opt_idx]
                                            .take()
                                            .expect("each option chip drawn once");
                                        draw_choice_chip(
                                            ui,
                                            state,
                                            non_sep,
                                            row_idx,
                                            item_id,
                                            opt_idx,
                                            &options[opt_idx],
                                            chip,
                                            is_active,
                                            options.len(),
                                            edit,
                                            pointer_moved,
                                            &mut clicked_chip,
                                            out,
                                        );
                                    }
                                },
                            );
                        });
                    } else {
                        ui.set_min_width(ROW_MAX_CONTENT_W);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 0.0;
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                ui.allocate_exact_size(
                                    egui::vec2(MARK_BOX_SIZE, MARK_BOX_SIZE),
                                    egui::Sense::hover(),
                                );
                                paint_structural_galley(ui, label_galley);
                                if let Some(dg) = detail_galley {
                                    paint_structural_galley(ui, dg);
                                }
                            });
                            ui.add_space(4.0);
                            let base_wrap_w = (ROW_MAX_CONTENT_W - ROW_LABEL_INDENT).max(60.0);
                            let mut lines =
                                wrap_chip_lines(&chip_widths, base_wrap_w, CHIP_WRAP_GAP_X);
                            let est_h = lines.len() as f32 * CHIP_LINE_H
                                + lines.len().saturating_sub(1) as f32 * CHIP_WRAP_GAP_Y;
                            let needs_scroll = est_h > CHOICE_SCROLL_MAX_H;
                            if needs_scroll {
                                let scroll_wrap_w = (base_wrap_w - SCROLLBAR_RESERVE_X).max(60.0);
                                lines =
                                    wrap_chip_lines(&chip_widths, scroll_wrap_w, CHIP_WRAP_GAP_X);
                            }
                            let mut draw_lines = |ui: &mut egui::Ui| {
                                ui.spacing_mut().item_spacing.y = CHIP_WRAP_GAP_Y;
                                for line in &lines {
                                    ui.horizontal(|ui| {
                                        ui.add_space(ROW_LABEL_INDENT);
                                        ui.spacing_mut().item_spacing.x = CHIP_WRAP_GAP_X;
                                        for &opt_idx in line {
                                            let chip = measured[opt_idx]
                                                .take()
                                                .expect("each option chip drawn once");
                                            draw_choice_chip(
                                                ui,
                                                state,
                                                non_sep,
                                                row_idx,
                                                item_id,
                                                opt_idx,
                                                &options[opt_idx],
                                                chip,
                                                is_active,
                                                options.len(),
                                                edit,
                                                pointer_moved,
                                                &mut clicked_chip,
                                                out,
                                            );
                                        }
                                    });
                                }
                            };
                            if needs_scroll {
                                egui::ScrollArea::vertical()
                                    .id_salt(("wall_menu_choice_scroll", item_id))
                                    .max_height(CHOICE_SCROLL_MAX_H)
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        draw_lines(ui);
                                    });
                            } else {
                                draw_lines(ui);
                            }
                        });
                    }
                });
        },
    );

    let row_resp = scope.response;
    let row_rect = row_resp.rect;
    if state.active_row == Some(row_idx) {
        ui.painter().set(
            bg_idx,
            egui::Shape::rect_filled(row_rect, 0.0, ACTIVE_ROW_BG),
        );
    }
    if pointer_moved && row_resp.hovered() {
        set_active_row(state, non_sep, row_idx);
    }
    if row_resp.clicked() && !clicked_chip && !options.is_empty() {
        set_active_row(state, non_sep, row_idx);
        let opt_idx = state.active_option.min(options.len() - 1);
        pick_choice_option(state, row_idx, item_id, &options[opt_idx], edit, out);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "hold-to-close row tracks both pointer and keyboard hold progress and paints its ring"
)]
pub(super) fn draw_hold_row(
    ui: &mut egui::Ui,
    state: &mut ContextMenuState,
    non_sep: &[&MenuItem],
    row_idx: usize,
    item_id: &str,
    label: &str,
    detail: Option<&str>,
    verb: &[String],
    pointer_moved: bool,
    now_secs: f64,
    hold_secs: f64,
    out: &mut Vec<String>,
) {
    let bg_idx = ui.painter().add(egui::Shape::Noop);
    let mut mark_rect = egui::Rect::NOTHING;
    let detail_galley = detail.map(|detail_text| {
        ui.painter().layout_no_wrap(
            detail_text.to_string(),
            egui::FontId::monospace(10.5),
            DETAIL_COLOR,
        )
    });
    let detail_reserve = detail_galley
        .as_ref()
        .map_or(0.0, |g| g.size().x + 12.0 + 6.0);
    // Structural: a hold row is one line capped to `MENU_MAX_WIDTH`; long names elide with `…`
    // and show the whole label on hover.
    let max_label_w = (ROW_MAX_CONTENT_W - ROW_LABEL_INDENT - detail_reserve).max(48.0);
    let (label_galley, label_cut) = elide_galley(
        ui.painter(),
        label,
        egui::FontId::proportional(12.5),
        TEXT_COLOR,
        max_label_w,
    );
    let needed_w =
        (ROW_LABEL_INDENT + label_galley.size().x + detail_reserve).min(ROW_MAX_CONTENT_W);

    let inner = egui::Frame::new()
        .inner_margin(egui::Margin {
            left: 6,
            right: 10,
            top: 3,
            bottom: 3,
        })
        .show(ui, |ui| {
            let row_w = ui
                .available_width()
                .clamp(MENU_MIN_WIDTH - ROW_MARGIN_X, ROW_MAX_CONTENT_W)
                .max(needed_w);
            ui.set_min_width(row_w);
            ui.set_max_width(ROW_MAX_CONTENT_W);
            ui.set_min_height(ROW_MIN_HEIGHT - 6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let (mrect, _) = ui.allocate_exact_size(
                    egui::vec2(MARK_BOX_SIZE, MARK_BOX_SIZE),
                    egui::Sense::hover(),
                );
                mark_rect = mrect;
                paint_structural_galley(ui, label_galley);
                if let Some(dg) = detail_galley {
                    ui.add_space(12.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        paint_structural_galley(ui, dg);
                    });
                }
            });
        });

    let row_rect = inner.response.rect;
    state.item_rects.insert(item_id.to_owned(), row_rect);
    let resp = ui.interact(
        row_rect,
        egui::Id::new(("wall_menu_hold", item_id)),
        egui::Sense::click_and_drag(),
    );
    let resp = if label_cut {
        resp.on_hover_text(label)
    } else {
        resp
    };
    if pointer_moved && resp.hovered() {
        set_active_row(state, non_sep, row_idx);
    }

    let pointer_pressed_inside = ui.ctx().input(|i| {
        i.pointer.primary_pressed()
            && i.pointer
                .interact_pos()
                .is_some_and(|pos| row_rect.contains(pos))
    });
    let pointer_still_holding = ui.ctx().input(|i| {
        i.pointer.primary_down()
            && i.pointer
                .interact_pos()
                .or_else(|| i.pointer.hover_pos())
                .is_some_and(|pos| row_rect.contains(pos))
    });

    if pointer_pressed_inside {
        set_active_row(state, non_sep, row_idx);
        if hold_secs <= 0.0 {
            state.hold = None;
            emit_verb(out, verb, false);
        } else if state.hold.is_none() {
            state.hold = Some(HoldProgress {
                item_id: item_id.to_owned(),
                started_at_secs: now_secs,
                source: HoldSource::Pointer,
            });
        }
    }

    // Cancel a pointer-initiated hold if released or pointer slid off the row.
    if state.hold.as_ref().is_some_and(|h| {
        h.item_id == item_id && h.source == HoldSource::Pointer && !pointer_still_holding
    }) {
        state.hold = None;
    }

    let mut progress: f32 = 0.0;
    if let Some(hold) = state.hold.as_ref().filter(|h| h.item_id == item_id) {
        let elapsed = (now_secs - hold.started_at_secs).max(0.0);
        if hold_secs <= 0.0 || elapsed >= hold_secs {
            state.hold = None;
            emit_verb(out, verb, false);
        } else {
            progress = (elapsed / hold_secs).clamp(0.0, 1.0) as f32;
            ui.ctx().request_repaint_after(Duration::from_millis(16));
        }
    }

    if state.active_row == Some(row_idx) {
        ui.painter().set(
            bg_idx,
            egui::Shape::rect_filled(row_rect, 0.0, ACTIVE_ROW_BG),
        );
    }

    let mark_color = if progress > 0.0 {
        REFUSED_COLOR
    } else {
        MARK_COLOR
    };
    ui.painter().text(
        mark_rect.center(),
        egui::Align2::CENTER_CENTER,
        "×",
        egui::FontId::monospace(12.0),
        mark_color,
    );
    if progress > 0.0 {
        crate::panels::paint_hold_ring(ui.painter(), mark_rect.center(), 7.5, progress);
    }
}

#[cfg(test)]
mod tests {
    use wall_core::geom::Point;
    use wall_core::input::Platform;
    use wall_core::menu::{MenuTarget, TerminalPart};

    use super::super::test_support::{
        key_down, key_up, make_raw_input, run_frame, sample_wall_state,
    };
    use super::super::{ContextMenuInput, ContextMenuState, OpenContextMenu};

    #[test]
    fn hold_close_cancels_on_early_release_and_fires_after_hold_duration() {
        let wall_state = sample_wall_state();
        let open = OpenContextMenu::from_wall(
            MenuTarget::Terminal {
                id: "t1".to_owned(),
                part: TerminalPart::Body,
            },
            Point::new(40.0, 40.0),
            &wall_state,
            &wall_state.config,
            Platform::Mac,
        );
        let input = ContextMenuInput {
            open: Some(open),
            close_hold_ms: 500.0,
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let mut state = ContextMenuState::default();

        // Jump to End ("close" hold row) and start holding Enter at t=1.0s.
        let (_, out_start, _) = run_frame(
            &ctx,
            &mut state,
            &input,
            make_raw_input(
                (800.0, 600.0),
                1.0,
                vec![key_down(egui::Key::End), key_down(egui::Key::Enter)],
            ),
        );
        assert!(out_start.is_empty());

        // Mid-hold at t=1.25s: still holding, not yet complete.
        let (_, out_mid, _) = run_frame(
            &ctx,
            &mut state,
            &input,
            make_raw_input((800.0, 600.0), 1.25, vec![]),
        );
        assert!(out_mid.is_empty());

        // Release early at t=1.30s -> cancels! Even at t=2.0s nothing fires.
        let (_, out_rel, _) = run_frame(
            &ctx,
            &mut state,
            &input,
            make_raw_input((800.0, 600.0), 1.30, vec![key_up(egui::Key::Enter)]),
        );
        let (_, out_after, _) = run_frame(
            &ctx,
            &mut state,
            &input,
            make_raw_input((800.0, 600.0), 2.0, vec![]),
        );
        assert!(out_rel.is_empty() && out_after.is_empty());

        // Hold again at t=3.0s through t=3.55s -> fires wall.close t1 and closes!
        let _ = run_frame(
            &ctx,
            &mut state,
            &input,
            make_raw_input((800.0, 600.0), 3.0, vec![key_down(egui::Key::Enter)]),
        );
        let (_, out_done, _) = run_frame(
            &ctx,
            &mut state,
            &input,
            make_raw_input((800.0, 600.0), 3.55, vec![]),
        );
        assert_eq!(out_done, vec!["wall.close t1", "wall.menu close"]);
    }

    /// t96 cut 2: an add-to option's label is sized by measuring it, so a wide one fits its
    /// chip where the old estimate (0.62 em a char) overflowed; a caption wraps whole.
    #[test]
    fn a_chip_label_is_measured_to_fit_and_a_caption_wraps() {
        use super::super::logic::{fit_font_size, ADD_TO_CHIP_W};
        let ctx = crate::test_support::make_ctx();
        let pass = |f: &mut dyn FnMut(&mut egui::Ui)| {
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| f(ui));
            out.textures_delta.clear();
            out
        };
        let _ = pass(&mut |_| ());
        let label = "WWWWWWWWWW";
        let mut fit = (0.0, 0.0, 0.0);
        let _ = pass(&mut |ui| {
            let width = |px: f32| {
                ui.painter()
                    .layout_no_wrap(label.to_string(), egui::FontId::proportional(px), TEXT_C)
                    .size()
                    .x
            };
            let px = fit_font_size(ui.painter(), label, 12.0, 9.0, ADD_TO_CHIP_W);
            let old_px = (ADD_TO_CHIP_W / (0.62 * label.len() as f32)).clamp(9.0, 12.0);
            fit = (width(px), width(old_px), px);
        });
        let (fits, old, px) = fit;
        assert!(old > ADD_TO_CHIP_W, "the old estimate overflowed: {old}");
        assert!(
            fits <= ADD_TO_CHIP_W,
            "{label:?} at {px} px is {fits} px wide"
        );
        // A caption longer than the menu wraps, whole.
        let caption = "terminal t1 · a long working directory name that will not fit on one line";
        let out = pass(&mut |ui| super::draw_caption(ui, caption, 300.0));
        let galley = out
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::epaint::Shape::Text(t) if t.galley.text() == caption => {
                    Some(t.galley.clone())
                }
                _ => None,
            })
            .expect("the caption is drawn whole");
        assert!(galley.rows.len() > 1 && !galley.elided);
    }

    const TEXT_C: egui::Color32 = egui::Color32::WHITE;
}
