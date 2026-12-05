//! Menu frame, header, separator, plain action, choice-chip, and hold-to-close row widgets.

use std::f32::consts::{FRAC_PI_2, TAU};
use std::time::Duration;

use wall_core::menu::{ChoiceOption, MenuItem, SizeEdit};

use super::logic::{
    emit_verb, fit_font_size, MARK_BOX_SIZE, MENU_MAX_WIDTH, MENU_MIN_WIDTH, ROW_MIN_HEIGHT,
};
use super::state::{
    pick_choice_option, set_active_row, ContextMenuState, HoldProgress, HoldSource, ACTIVE_ROW_BG,
    BORDER_COLOR, BOX_BG, CAPTION_COLOR, CHIP_ACTIVE_BORDER, CHIP_ON_BG, CHIP_ON_TEXT,
    CHIP_TEXT_COLOR, DETAIL_COLOR, MARK_COLOR, REFUSED_COLOR, SEP_COLOR, TEXT_COLOR,
};

pub(super) fn menu_area(ctx: &egui::Context, top_left: egui::Pos2) -> egui::Area {
    let _ = ctx;
    egui::Area::new(egui::Id::new("wall_context_menu"))
        .fixed_pos(top_left)
        .order(crate::wall::panels::layer::POPUP)
        .constrain(false)
        .interactable(true)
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

pub(super) fn draw_caption(ui: &mut egui::Ui, caption: &str) {
    let font_px = fit_font_size(caption, 11.0, 8.5, MENU_MAX_WIDTH - 36.0);
    egui::Frame::new()
        .inner_margin(egui::Margin {
            left: 26,
            right: 10,
            top: 2,
            bottom: 4,
        })
        .show(ui, |ui| {
            ui.set_min_width(MENU_MIN_WIDTH - 36.0);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(caption)
                        .font(egui::FontId::monospace(font_px))
                        .color(CAPTION_COLOR),
                )
                .truncate(),
            );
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
                    .font(egui::FontId::monospace(11.5))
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
    let inner = egui::Frame::new()
        .inner_margin(egui::Margin {
            left: 6,
            right: 10,
            top: 3,
            bottom: 3,
        })
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width().max(MENU_MIN_WIDTH - 16.0));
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
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(label)
                            .font(egui::FontId::monospace(12.5))
                            .color(TEXT_COLOR),
                    )
                    .selectable(false),
                );
                if let Some(detail_text) = detail {
                    ui.add_space(12.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(detail_text)
                                    .font(egui::FontId::monospace(10.5))
                                    .color(DETAIL_COLOR),
                            )
                            .selectable(false),
                        );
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
    ui.interact(full_rect, id, egui::Sense::click())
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

    // The row senses its click BELOW its chips (`UiBuilder::sense`): egui gives a
    // press to the last widget registered under it, and until 2026-11-28 the row
    // was registered after its chips, so it took every chip's hover and click and
    // a click on a chip picked whichever option was highlighted already (Ivan:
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
                    ui.set_min_width(ui.available_width().max(MENU_MIN_WIDTH - 16.0));
                    ui.set_min_height(ROW_MIN_HEIGHT - 6.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.allocate_exact_size(
                            egui::vec2(MARK_BOX_SIZE, MARK_BOX_SIZE),
                            egui::Sense::hover(),
                        );
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(label)
                                    .font(egui::FontId::monospace(12.5))
                                    .color(TEXT_COLOR),
                            )
                            .selectable(false),
                        );
                        if let Some(detail_text) = detail {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(detail_text)
                                        .font(egui::FontId::monospace(10.5))
                                        .color(DETAIL_COLOR),
                                )
                                .selectable(false),
                            );
                        }
                        ui.add_space(10.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 2.0;
                            for (opt_idx, opt) in options.iter().enumerate().rev() {
                                let opt_highlighted = is_active
                                    && state.active_option.min(options.len().saturating_sub(1))
                                        == opt_idx;
                                let font_px = if item_id == "add-to" {
                                    fit_font_size(&opt.label, 12.0, 9.0, 108.0)
                                } else {
                                    12.0
                                };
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
                                let chip_text_color = if opt.on {
                                    CHIP_ON_TEXT
                                } else {
                                    CHIP_TEXT_COLOR
                                };
                                let chip_inner = egui::Frame::new()
                                    .fill(chip_fill)
                                    .stroke(chip_stroke)
                                    .corner_radius(4.0)
                                    .inner_margin(egui::Margin::symmetric(6, 1))
                                    .show(ui, |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(&opt.label)
                                                    .font(egui::FontId::monospace(font_px))
                                                    .color(chip_text_color),
                                            )
                                            .selectable(false),
                                        )
                                    });
                                let chip_resp = ui.interact(
                                    chip_inner.response.rect,
                                    egui::Id::new(("wall_menu_chip", item_id, &opt.id)),
                                    egui::Sense::click(),
                                );
                                state
                                    .chip_rects
                                    .insert(format!("{item_id}.{}", opt.id), chip_resp.rect);
                                if pointer_moved && chip_resp.hovered() {
                                    set_active_row(state, non_sep, row_idx);
                                    state.active_option = opt_idx;
                                }
                                if chip_resp.clicked() {
                                    clicked_chip = true;
                                    set_active_row(state, non_sep, row_idx);
                                    state.active_option = opt_idx;
                                    pick_choice_option(state, row_idx, item_id, opt, edit, out);
                                }
                            }
                        });
                    });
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

    let inner = egui::Frame::new()
        .inner_margin(egui::Margin {
            left: 6,
            right: 10,
            top: 3,
            bottom: 3,
        })
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width().max(MENU_MIN_WIDTH - 16.0));
            ui.set_min_height(ROW_MIN_HEIGHT - 6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let (mrect, _) = ui.allocate_exact_size(
                    egui::vec2(MARK_BOX_SIZE, MARK_BOX_SIZE),
                    egui::Sense::hover(),
                );
                mark_rect = mrect;
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(label)
                            .font(egui::FontId::monospace(12.5))
                            .color(TEXT_COLOR),
                    )
                    .selectable(false),
                );
                if let Some(detail_text) = detail {
                    ui.add_space(12.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(detail_text)
                                    .font(egui::FontId::monospace(10.5))
                                    .color(DETAIL_COLOR),
                            )
                            .selectable(false),
                        );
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
        paint_hold_ring(ui.painter(), mark_rect.center(), 7.5, progress);
    }
}

fn paint_hold_ring(painter: &egui::Painter, center: egui::Pos2, radius: f32, progress: f32) {
    let track_color = egui::Color32::from_rgba_unmultiplied(0xe5, 0x53, 0x4b, 48);
    painter.circle_stroke(center, radius, egui::Stroke::new(1.4, track_color));

    let clamped = progress.clamp(0.0, 1.0);
    if clamped <= 0.0 {
        return;
    }
    let steps = ((clamped * 32.0).ceil() as usize).max(2);
    let mut points = Vec::with_capacity(steps + 1);
    for step in 0..=steps {
        let t = (step as f32 / steps as f32) * clamped;
        let angle = -FRAC_PI_2 + t * TAU;
        let (sin_a, cos_a) = angle.sin_cos();
        points.push(egui::pos2(
            center.x + radius * cos_a,
            center.y + radius * sin_a,
        ));
    }
    painter.add(egui::Shape::line(
        points,
        egui::Stroke::new(1.6, REFUSED_COLOR),
    ));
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
}
