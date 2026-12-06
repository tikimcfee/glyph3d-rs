//! Header, section sidebar list, narrow section chips, and search results section headings.

use wall_core::settings::{SettingRow, SettingsView};
use wall_core::store::PanelSide;

use crate::panels::theme::BTN_ON_BG;
use crate::panels::{handle_head_drag, HeadDragSpec};

use super::super::{
    dock_buttons_rtl, ACTIVE_ROW_BG, BRIGHT, DESC_TEXT, HEAD_BORDER, HOVER_ROW_BG, KEY_TEXT, LABEL,
    MUTED, OK_GREEN,
};
use super::logic::{section_lines, SectionLine, SectionPick, SECTION_ROW_H};
use super::state::SettingsState;

/// The header: the title (the handle a floating window is moved by) and the
/// dock and close buttons.
pub(super) fn draw_header(
    ui: &mut egui::Ui,
    state: &mut SettingsState,
    side: PanelSide,
    width: f32,
    drag_spec: &HeadDragSpec<'_>,
    close_title: &str,
    out: &mut Vec<String>,
) {
    let head_rect = egui::Frame::NONE
        .inner_margin(egui::Margin {
            left: 12,
            right: 6,
            top: 6,
            bottom: 5,
        })
        .show(ui, |ui| {
            let header_w = (width - 18.0).max(40.0);
            ui.allocate_ui_with_layout(
                egui::vec2(header_w, 18.0),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(2.0, 0.0);
                    dock_buttons_rtl(ui, "wall.settings", side, close_title, out);

                    let avail = ui.available_width().max(24.0);
                    let (title_rect, title_resp) = ui.allocate_exact_size(
                        egui::vec2(avail, 18.0),
                        if side == PanelSide::Float {
                            egui::Sense::drag()
                        } else {
                            egui::Sense::hover()
                        },
                    );
                    let galley = ui.painter().layout_no_wrap(
                        "settings".to_string(),
                        egui::FontId::proportional(12.0),
                        MUTED,
                    );
                    ui.painter().galley(
                        egui::pos2(
                            title_rect.left(),
                            title_rect.center().y - galley.size().y * 0.5,
                        ),
                        galley,
                        MUTED,
                    );
                    state.header_drag_rect = Some(title_rect);
                    let _ = handle_head_drag(ui, &title_resp, drag_spec, &mut state.head_drag, out);
                },
            );
        })
        .response
        .rect;
    ui.painter().line_segment(
        [
            egui::pos2(head_rect.left(), head_rect.bottom()),
            egui::pos2(head_rect.right(), head_rect.bottom()),
        ],
        egui::Stroke::new(1.0, HEAD_BORDER),
    );
}

/// The section list down the window's left: one line a section, the one
/// shown lit. While searching each has the number of matches in it, a
/// section with none is dimmed, and `all results` heads the list.
pub(super) fn draw_section_list(
    ui: &mut egui::Ui,
    view: &SettingsView<'_>,
    state: &mut SettingsState,
    picked: &mut Option<SectionPick>,
) {
    let list_w = ui.max_rect().width();
    egui::ScrollArea::vertical()
        .id_salt("wall_settings_sections")
        .max_height(ui.max_rect().height())
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width(list_w);
            ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
            ui.add_space(6.0);
            for SectionLine {
                key,
                title,
                count,
                selected,
                pick,
            } in section_lines(view)
            {
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(list_w, SECTION_ROW_H), egui::Sense::hover());
                state.section_rects.insert(key.to_string(), rect);
                let live = pick.is_some();
                let resp = ui.interact(
                    rect,
                    ui.make_persistent_id(("wall_settings_section", key)),
                    if live {
                        egui::Sense::click()
                    } else {
                        egui::Sense::hover()
                    },
                );
                if ui.is_rect_visible(rect) {
                    if selected {
                        ui.painter()
                            .rect_filled(rect, egui::CornerRadius::ZERO, ACTIVE_ROW_BG);
                        ui.painter().rect_filled(
                            egui::Rect::from_min_size(rect.min, egui::vec2(2.0, rect.height())),
                            egui::CornerRadius::ZERO,
                            OK_GREEN,
                        );
                    } else if live && resp.hovered() {
                        ui.painter()
                            .rect_filled(rect, egui::CornerRadius::ZERO, HOVER_ROW_BG);
                    }
                    let fg = if selected {
                        BRIGHT
                    } else if live {
                        LABEL
                    } else {
                        KEY_TEXT
                    };
                    let count_w = count.map_or(0.0, |n| {
                        let galley = ui.painter().layout_no_wrap(
                            n.to_string(),
                            egui::FontId::monospace(11.0),
                            if live { MUTED } else { KEY_TEXT },
                        );
                        let w = galley.size().x;
                        ui.painter().galley(
                            egui::pos2(
                                rect.right() - 12.0 - w,
                                rect.center().y - galley.size().y * 0.5,
                            ),
                            galley,
                            MUTED,
                        );
                        w + 8.0
                    });
                    paint_section_title(
                        ui,
                        &resp,
                        rect,
                        &title,
                        fg,
                        (list_w - 14.0 - 12.0 - count_w).max(20.0),
                    );
                }
                if live && resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if resp.clicked() {
                    *picked = pick;
                }
            }
            ui.add_space(6.0);
        });
}

/// The narrow layout's section list: a wrapping row of chips above the
/// settings. Returns the height it took.
pub(super) fn draw_section_chips(
    ui: &mut egui::Ui,
    view: &SettingsView<'_>,
    state: &mut SettingsState,
    picked: &mut Option<SectionPick>,
) -> f32 {
    let top = ui.cursor().top();
    let full = ui.max_rect();
    egui::Frame::NONE
        .inner_margin(egui::Margin {
            left: 10,
            right: 10,
            top: 8,
            bottom: 8,
        })
        .show(ui, |ui| {
            ui.set_width((full.width() - 20.0).max(40.0));
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                for SectionLine {
                    key,
                    title,
                    count,
                    selected,
                    pick,
                } in section_lines(view)
                {
                    let live = pick.is_some();
                    let text = match count {
                        Some(n) => format!("{title} {n}"),
                        None => title,
                    };
                    let fg = if selected {
                        BRIGHT
                    } else if live {
                        DESC_TEXT
                    } else {
                        KEY_TEXT
                    };
                    let galley =
                        ui.painter()
                            .layout_no_wrap(text, egui::FontId::proportional(11.5), fg);
                    let (_id, rect) = ui.allocate_space(egui::vec2(galley.size().x + 14.0, 20.0));
                    state.section_rects.insert(key.to_string(), rect);
                    let resp = ui.interact(
                        rect,
                        ui.make_persistent_id(("wall_settings_section", key)),
                        if live {
                            egui::Sense::click()
                        } else {
                            egui::Sense::hover()
                        },
                    );
                    if ui.is_rect_visible(rect) {
                        if selected {
                            ui.painter()
                                .rect_filled(rect, egui::CornerRadius::same(4), BTN_ON_BG);
                        } else if live && resp.hovered() {
                            ui.painter().rect_filled(
                                rect,
                                egui::CornerRadius::same(4),
                                HOVER_ROW_BG,
                            );
                        } else {
                            ui.painter().rect_stroke(
                                rect,
                                egui::CornerRadius::same(4),
                                egui::Stroke::new(1.0, HEAD_BORDER),
                                egui::StrokeKind::Inside,
                            );
                        }
                        ui.painter().galley(
                            egui::pos2(
                                rect.center().x - galley.size().x * 0.5,
                                rect.center().y - galley.size().y * 0.5,
                            ),
                            galley,
                            fg,
                        );
                    }
                    if live && resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if resp.clicked() {
                        *picked = pick;
                    }
                }
            });
        });
    let bottom = ui.cursor().top();
    ui.painter()
        .hline(full.x_range(), bottom, egui::Stroke::new(1.0, HEAD_BORDER));
    bottom - top + 1.0
}

/// The heading over one section's run of matches in a search's results.
pub(super) fn draw_results_heading(
    ui: &mut egui::Ui,
    pane_w: f32,
    row: &SettingRow<'_>,
    view: &SettingsView<'_>,
    picked: &mut Option<SectionPick>,
) {
    let count = view
        .sections
        .iter()
        .find(|s| s.section.id == row.section.id)
        .map_or(0, |s| s.count);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(pane_w, 30.0), egui::Sense::hover());
    let resp = ui.interact(
        rect,
        ui.make_persistent_id(("wall_settings_results_heading", row.section.id)),
        egui::Sense::click(),
    );
    if ui.is_rect_visible(rect) {
        ui.painter().hline(
            (rect.left() + 18.0)..=(rect.right() - 16.0),
            rect.top(),
            egui::Stroke::new(1.0, HEAD_BORDER),
        );
        let fg = if resp.hovered() { BRIGHT } else { LABEL };
        let title = ui.painter().layout_no_wrap(
            row.section.title.to_string(),
            egui::FontId::proportional(12.0),
            fg,
        );
        let title_w = title.size().x;
        let y = rect.bottom() - 6.0 - title.size().y;
        ui.painter()
            .galley(egui::pos2(rect.left() + 18.0, y), title, fg);
        ui.painter().text(
            egui::pos2(rect.left() + 18.0 + title_w + 8.0, y + 1.0),
            egui::Align2::LEFT_TOP,
            count.to_string(),
            egui::FontId::monospace(11.0),
            MUTED,
        );
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if resp
        .on_hover_text(format!("show only the matches in {}", row.section.title))
        .clicked()
    {
        *picked = Some(SectionPick::Section(row.section.id));
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{click, key_press, knobs_in, open_input, run_frame};
    use super::super::{SettingsState, ALL_RESULTS};

    #[test]
    fn the_window_is_a_section_list_beside_one_sections_settings() {
        const VIEW: (f32, f32) = (1400.0, 900.0);
        let ctx = egui::Context::default();
        let mut state = SettingsState::default();
        let mut input = open_input();

        // Floating and never placed: a window of its own size, in the
        // middle, under the topbar.
        let (out, texts) = run_frame(&ctx, Vec::new(), VIEW, &mut state, &input);
        assert!(out.is_empty());
        let rect = state.last_rect.unwrap();
        assert_eq!((rect.width(), rect.height()), (780.0, 560.0));
        assert_eq!(rect.center().x, 700.0);
        assert!(rect.top() >= 46.0 && rect.bottom() <= 900.0, "{rect:?}");

        // The list: every section, top to bottom, the first one shown.
        let listed: Vec<&str> = {
            let mut by_y: Vec<(&String, &egui::Rect)> = state.section_rects.iter().collect();
            by_y.sort_by(|a, b| a.1.top().total_cmp(&b.1.top()));
            by_y.into_iter().map(|(k, _)| k.as_str()).collect()
        };
        assert_eq!(
            listed,
            [
                "terminals",
                "text",
                "canvas",
                "groups",
                "fullscreen",
                "selection",
                "input",
                "agent",
                "status"
            ]
        );
        // The list is a column down the left; the settings are right of it.
        let list_right = state.section_rects["terminals"].right();
        assert!(state
            .section_rects
            .values()
            .all(|r| r.left() == rect.left() + 1.0));
        assert_eq!(state.shown_section.as_deref(), Some("terminals"));
        assert_eq!(state.visible_count, knobs_in("terminals").len());
        for key in knobs_in("terminals") {
            assert!(state.control_rects[key].left() > list_right, "{key}");
        }
        // The search is above both.
        let search_text = texts.iter().any(|t| t == "search settings…");
        assert!(search_text, "{texts:?}");

        // Each setting: a plain label and one line saying what it does. The
        // knob's key and its long description are not on the page.
        for needle in [
            "Terminals",
            "New terminal size",
            "How big a new terminal opens, in columns by rows.",
            "Hold to close",
            "How long you hold the close button before a terminal is closed.",
        ] {
            assert!(
                texts.iter().any(|t| t == needle),
                "missing {needle:?} in {texts:?}"
            );
        }
        assert!(!texts
            .iter()
            .any(|t| t == "closeHoldMs" || t == "newTerminalSize"));
        assert!(!texts
            .iter()
            .any(|t| t.contains("its ring fills over this time")));

        // A click on a section sends the verb, and the window shows the
        // section on the next pass without waiting for the wall.
        let text_line = state.section_rects["text"].center();
        assert_eq!(
            click(&ctx, text_line, VIEW, &mut state, &input),
            vec!["wall.settings section text"]
        );
        let (_, texts) = run_frame(&ctx, Vec::new(), VIEW, &mut state, &input);
        assert_eq!(state.shown_section.as_deref(), Some("text"));
        assert_eq!(state.visible_count, knobs_in("text").len());
        assert!(texts
            .iter()
            .any(|t| t == "The font terminals are drawn in."));
        // The same click again asks for nothing.
        assert!(click(&ctx, text_line, VIEW, &mut state, &input).is_empty());

        // The wall's answer is what counts from then on: here it stored
        // the choice, and later something else moved it.
        input.placement.section = Some("text".to_string());
        run_frame(&ctx, Vec::new(), VIEW, &mut state, &input);
        assert_eq!(state.shown_section.as_deref(), Some("text"));
        input.placement.section = Some("groups".to_string());
        run_frame(&ctx, Vec::new(), VIEW, &mut state, &input);
        assert_eq!(state.shown_section.as_deref(), Some("groups"));

        // Page Down and Page Up step through the list, stopping at its ends.
        let (out, _) = run_frame(
            &ctx,
            vec![key_press(egui::Key::PageDown)],
            VIEW,
            &mut state,
            &input,
        );
        assert_eq!(out, vec!["wall.settings section fullscreen"]);
        input.placement.section = Some("terminals".to_string());
        run_frame(&ctx, Vec::new(), VIEW, &mut state, &input);
        let (out, _) = run_frame(
            &ctx,
            vec![key_press(egui::Key::PageUp)],
            VIEW,
            &mut state,
            &input,
        );
        assert!(out.is_empty(), "{out:?}");

        // Dragged narrower than two panes have room for, the sections are
        // chips above the settings, across the window.
        input.placement.size.float_width = Some(480.0);
        run_frame(&ctx, Vec::new(), VIEW, &mut state, &input);
        let rect = state.last_rect.unwrap();
        assert_eq!(rect.width(), 480.0);
        let chips_bottom = state
            .section_rects
            .values()
            .map(|r| r.bottom())
            .fold(0.0_f32, f32::max);
        assert_eq!(state.section_rects.len(), 9);
        assert!(state
            .section_rects
            .values()
            .any(|r| r.left() > rect.center().x));
        for key in knobs_in("terminals") {
            let control = state.control_rects[key];
            assert!(control.top() > chips_bottom, "{key}");
        }
    }

    #[test]
    fn a_search_reads_every_section_and_says_which_each_match_is_in() {
        const VIEW: (f32, f32) = (1400.0, 900.0);
        let ctx = egui::Context::default();
        let mut state = SettingsState::default();
        let mut input = open_input();
        input.placement.section = Some("agent".to_string());
        run_frame(&ctx, Vec::new(), VIEW, &mut state, &input);
        assert_eq!(state.shown_section.as_deref(), Some("agent"));

        // Typing searches every section, whichever was shown.
        run_frame(
            &ctx,
            vec![egui::Event::Text("colour".to_string())],
            VIEW,
            &mut state,
            &input,
        );
        let (_, texts) = run_frame(&ctx, Vec::new(), VIEW, &mut state, &input);
        assert_eq!(state.shown_section, None);
        assert_eq!(state.visible_count, 6);
        assert!(
            texts.iter().any(|t| t == "6 settings match “colour”"),
            "{texts:?}"
        );
        // Each run of matches is under its section's name, and the list
        // counts the matches in each section, `All results` first.
        for heading in ["Text", "Canvas & grid", "Selection & copy", "All results"] {
            assert!(
                texts.iter().any(|t| t == heading),
                "missing {heading:?} in {texts:?}"
            );
        }
        let all = state.section_rects[ALL_RESULTS];
        assert!(state
            .section_rects
            .iter()
            .all(|(k, r)| k == ALL_RESULTS || r.top() > all.top()));
        // The match is marked where it is: here in the label.
        for key in [
            "boldIsBright",
            "background",
            "gridMinorColor",
            "gridMajorColor",
            "selectionColor",
            "selectionForeground",
        ] {
            assert!(state.control_rects.contains_key(key), "{key}");
        }

        // A click on a section narrows the results to it: the window's own
        // business, so nothing is sent.
        let canvas = state.section_rects["canvas"].center();
        assert!(click(&ctx, canvas, VIEW, &mut state, &input).is_empty());
        let (_, texts) = run_frame(&ctx, Vec::new(), VIEW, &mut state, &input);
        assert_eq!(state.shown_section.as_deref(), Some("canvas"));
        assert_eq!(state.visible_count, 3);
        assert!(
            texts
                .iter()
                .any(|t| t == "3 of 6 matches for “colour”, in Canvas & grid"),
            "{texts:?}"
        );
        // A section with no match is listed, dimmed, and a click on it does nothing.
        let agent = state.section_rects["agent"].center();
        assert!(click(&ctx, agent, VIEW, &mut state, &input).is_empty());
        run_frame(&ctx, Vec::new(), VIEW, &mut state, &input);
        assert_eq!(state.shown_section.as_deref(), Some("canvas"));
        // `All results` widens it again.
        let all = state.section_rects[ALL_RESULTS].center();
        assert!(click(&ctx, all, VIEW, &mut state, &input).is_empty());
        run_frame(&ctx, Vec::new(), VIEW, &mut state, &input);
        assert_eq!(
            (state.shown_section.clone(), state.visible_count),
            (None, 6)
        );

        // Narrowed again, then the search cleared: the window stays in that
        // section, which is the wall's to keep.
        let canvas = state.section_rects["canvas"].center();
        click(&ctx, canvas, VIEW, &mut state, &input);
        let (out, _) = run_frame(
            &ctx,
            vec![key_press(egui::Key::Escape)],
            VIEW,
            &mut state,
            &input,
        );
        assert_eq!(out, vec!["wall.settings section canvas"]);
        assert_eq!(state.query, "");
        run_frame(&ctx, Vec::new(), VIEW, &mut state, &input);
        assert_eq!(state.shown_section.as_deref(), Some("canvas"));
        assert_eq!(state.visible_count, knobs_in("canvas").len());

        // A match only in a knob's key or long description shows where it
        // was: the key is on the page then, and only then.
        state.query = "closehold".to_string();
        let (_, texts) = run_frame(&ctx, Vec::new(), VIEW, &mut state, &input);
        assert_eq!(state.visible_count, 1);
        assert!(texts.iter().any(|t| t == "closeHoldMs"), "{texts:?}");
        state.query = "ring fills".to_string();
        let (_, texts) = run_frame(&ctx, Vec::new(), VIEW, &mut state, &input);
        assert_eq!(state.visible_count, 1);
        assert!(
            texts
                .iter()
                .any(|t| t.contains("its ring fills over this time")),
            "{texts:?}"
        );
    }
}

/// A section's title in the settings list, `max_w` wide at most. Structural: a section is one
/// row of the list; cut, its title hovers whole (on `resp`, the row's response).
pub(super) fn paint_section_title(
    ui: &egui::Ui,
    resp: &egui::Response,
    rect: egui::Rect,
    title: &str,
    fg: egui::Color32,
    max_w: f32,
) {
    let (galley, cut) = crate::panels::text::elide_galley(
        ui.painter(),
        title,
        egui::FontId::proportional(12.5),
        fg,
        max_w,
    );
    if cut {
        resp.clone().on_hover_text(title);
    }
    ui.painter().galley(
        egui::pos2(rect.left() + 14.0, rect.center().y - galley.size().y * 0.5),
        galley,
        fg,
    );
}

#[cfg(test)]
mod title_tests {
    use super::paint_section_title;

    /// t96 cut 2 review: a settings title cut to its row hovers whole; one that fits does not.
    #[test]
    fn a_cut_section_title_hovers_whole_and_one_that_fits_does_not() {
        let ctx = crate::test_support::make_ctx();
        ctx.global_style_mut(|s| s.interaction.tooltip_delay = 0.0);
        let long = "Keyboard, mouse, trackpad and every other way in";
        let mut t = 0.0;
        // How many painted texts read `title`, with the pointer on the row or away.
        let mut count = |title: &str, max_w: f32, on_row: bool| {
            let at = if on_row {
                egui::pos2(60.0, 20.0)
            } else {
                egui::pos2(350.0, 250.0)
            };
            let mut n = 0;
            for _ in 0..4 {
                t += 0.1;
                let raw = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(400.0, 300.0),
                    )),
                    time: Some(t),
                    events: vec![egui::Event::PointerMoved(at)],
                    ..Default::default()
                };
                let mut full = ctx.run_ui(raw, |ui| {
                    let (rect, resp) =
                        ui.allocate_exact_size(egui::vec2(200.0, 28.0), egui::Sense::click());
                    paint_section_title(ui, &resp, rect, title, egui::Color32::WHITE, max_w);
                });
                full.textures_delta.clear();
                n = crate::test_support::collect_shape_texts(&full.shapes)
                    .iter()
                    .filter(|t| *t == title)
                    .count();
            }
            n
        };
        let away = count(long, 90.0, false);
        let over = count(long, 90.0, true);
        assert!(
            over > away,
            "the cut title hovers whole: {away} away, {over} over"
        );
        let fits = "Text";
        assert_eq!(
            count(fits, 180.0, true),
            count(fits, 180.0, false),
            "no hover for a fit"
        );
    }
}
