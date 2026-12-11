//! Inline rename and custom `cols × rows` size editor rows for the context menu.

use wall_core::menu::{check_size, SizeEdit};

use crate::panels::theme::{BORDER_COLOR, FIELD_BG};

use super::logic::{emit_close, emit_verb, SizeField, MARK_BOX_SIZE, MENU_MIN_WIDTH};
use super::state::{
    ContextMenuState, ACTIVE_ROW_BG, CHIP_ON_TEXT, DETAIL_COLOR, FIELD_FOCUS_BORDER, REFUSED_COLOR,
    TEXT_COLOR,
};

/// The egui id of an always-open text field row.
pub(super) fn field_id(item_id: &str) -> egui::Id {
    egui::Id::new(("wall_menu_field", item_id))
}

/// An always-open labelled text field ([`wall_core::menu::MenuItem::Field`]): each edit
/// dispatches `verb` with the text appended (the menu stays open).
#[expect(
    clippy::too_many_arguments,
    reason = "a field row draws its item's label, value, placeholder and verb, with the menu state and output sink"
)]
pub(super) fn draw_field_row(
    ui: &mut egui::Ui,
    state: &mut ContextMenuState,
    item_id: &str,
    label: &str,
    value: &str,
    placeholder: &str,
    verb: &[String],
    out: &mut Vec<String>,
) {
    let id = field_id(item_id);
    let focused = ui.ctx().memory(|m| m.has_focus(id));
    let (text, seen) = state
        .fields
        .entry(item_id.to_owned())
        .or_insert_with(|| (value.to_owned(), value.to_owned()));
    if seen != value {
        // The wall changed it (its own edit coming back, or a new suggestion): show the wall's.
        value.clone_into(text);
        value.clone_into(seen);
    }
    egui::Frame::new()
        .inner_margin(egui::Margin {
            left: 26,
            right: 10,
            top: 2,
            bottom: 2,
        })
        .show(ui, |ui| {
            ui.set_min_width(MENU_MIN_WIDTH - 36.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let (label_rect, _) =
                    ui.allocate_exact_size(egui::vec2(52.0, 18.0), egui::Sense::hover());
                ui.painter().text(
                    label_rect.left_center(),
                    egui::Align2::LEFT_CENTER,
                    label,
                    egui::FontId::proportional(12.0),
                    DETAIL_COLOR,
                );
                egui::Frame::new()
                    .fill(FIELD_BG)
                    .stroke(egui::Stroke::new(
                        1.0,
                        if focused {
                            FIELD_FOCUS_BORDER
                        } else {
                            BORDER_COLOR
                        },
                    ))
                    .corner_radius(4.0)
                    .inner_margin(egui::Margin::symmetric(6, 2))
                    .show(ui, |ui| {
                        let resp = ui.add(
                            egui::TextEdit::singleline(text)
                                .id(id)
                                .frame(egui::Frame::NONE)
                                .hint_text(placeholder)
                                .font(egui::FontId::monospace(12.5))
                                .text_color(CHIP_ON_TEXT)
                                .desired_width(ui.available_width().max(180.0)),
                        );
                        if resp.changed() {
                            let mut full = verb.to_vec();
                            full.push(text.clone());
                            emit_verb(out, &full, true);
                        }
                    });
            });
        });
}

#[expect(
    clippy::too_many_arguments,
    reason = "inline rename row needs state, target item metadata, intercepted key flags, and output sink"
)]
pub(super) fn draw_rename_editor_row(
    ui: &mut egui::Ui,
    state: &mut ContextMenuState,
    item_id: &str,
    verb: &[String],
    placeholder: &str,
    inline_enter: bool,
    inline_escape: bool,
    out: &mut Vec<String>,
) {
    let field_id = egui::Id::new(("wall_menu_rename", item_id));
    if let Some(ren) = &mut state.renaming {
        if ren.request_focus {
            ui.ctx().memory_mut(|m| m.request_focus(field_id));
            ren.request_focus = false;
        }
    }

    let bg_idx = ui.painter().add(egui::Shape::Noop);
    let inner = egui::Frame::new()
        .inner_margin(egui::Margin {
            left: 26,
            right: 10,
            top: 3,
            bottom: 3,
        })
        .show(ui, |ui| {
            ui.set_min_width(MENU_MIN_WIDTH - 36.0);
            if let Some(ren) = &mut state.renaming {
                egui::Frame::new()
                    .fill(FIELD_BG)
                    .stroke(egui::Stroke::new(1.0, FIELD_FOCUS_BORDER))
                    .corner_radius(4.0)
                    .inner_margin(egui::Margin::symmetric(6, 2))
                    .show(ui, |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut ren.text)
                                .id(field_id)
                                .frame(egui::Frame::NONE)
                                .hint_text(placeholder)
                                .font(egui::FontId::monospace(12.5))
                                .text_color(CHIP_ON_TEXT)
                                .desired_width((ui.available_width()).max(140.0)),
                        );
                    });
            }
        });
    ui.painter().set(
        bg_idx,
        egui::Shape::rect_filled(inner.response.rect, 0.0, ACTIVE_ROW_BG),
    );

    if inline_escape {
        state.renaming = None;
        emit_close(out);
    } else if inline_enter {
        if let Some(ren) = state.renaming.take() {
            let trimmed = ren.text.trim();
            let mut full_verb = verb.to_vec();
            if !trimmed.is_empty() {
                full_verb.push(trimmed.to_owned());
            }
            emit_verb(out, &full_verb, false);
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "custom cols x rows editor renders two fields, Tab/Enter/Esc routing, and check_size error text"
)]
pub(super) fn draw_sizing_editor_row(
    ui: &mut egui::Ui,
    state: &mut ContextMenuState,
    item_id: &str,
    label: &str,
    size_edit: &SizeEdit,
    external_error: Option<&str>,
    inline_tab: bool,
    inline_enter: bool,
    inline_escape: bool,
    out: &mut Vec<String>,
) {
    let cols_id = egui::Id::new(("wall_menu_size_cols", item_id));
    let rows_id = egui::Id::new(("wall_menu_size_rows", item_id));

    if let Some(sz) = &mut state.sizing {
        if inline_tab {
            sz.focused_field = sz.focused_field.other();
        }
        let target_id = match sz.focused_field {
            SizeField::Cols => cols_id,
            SizeField::Rows => rows_id,
        };
        ui.ctx().memory_mut(|m| m.request_focus(target_id));
    }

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
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.allocate_exact_size(
                    egui::vec2(MARK_BOX_SIZE, MARK_BOX_SIZE),
                    egui::Sense::hover(),
                );
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(label)
                            .font(egui::FontId::proportional(12.5))
                            .color(TEXT_COLOR),
                    )
                    .selectable(false),
                );
                ui.add_space(10.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    if let Some(sz) = &mut state.sizing {
                        let rows_focused = sz.focused_field == SizeField::Rows;
                        let rows_resp =
                            draw_numeric_size_box(ui, rows_id, &mut sz.rows, rows_focused);
                        ui.label(
                            egui::RichText::new("×")
                                .font(egui::FontId::monospace(12.0))
                                .color(DETAIL_COLOR),
                        );
                        let cols_focused = sz.focused_field == SizeField::Cols;
                        let cols_resp =
                            draw_numeric_size_box(ui, cols_id, &mut sz.cols, cols_focused);

                        if !inline_tab {
                            if rows_resp.clicked() {
                                sz.focused_field = SizeField::Rows;
                                ui.ctx().memory_mut(|m| m.request_focus(rows_id));
                            } else if cols_resp.clicked() {
                                sz.focused_field = SizeField::Cols;
                                ui.ctx().memory_mut(|m| m.request_focus(cols_id));
                            }
                        }
                        if cols_resp.changed() || rows_resp.changed() {
                            sz.error.clear();
                        }
                    }
                });
            });
        });

    ui.painter().set(
        bg_idx,
        egui::Shape::rect_filled(inner.response.rect, 0.0, ACTIVE_ROW_BG),
    );

    if inline_escape {
        state.sizing = None;
        return;
    }

    if inline_enter {
        if let Some(sz) = &mut state.sizing {
            match check_size(&sz.cols, &sz.rows) {
                Ok(valid) => {
                    let mut full_verb = size_edit.verb.clone();
                    full_verb.push(valid.cols.to_string());
                    full_verb.push(valid.rows.to_string());
                    state.sizing = None;
                    emit_verb(out, &full_verb, false);
                    return;
                }
                Err(reason) => {
                    sz.error = reason;
                }
            }
        }
    }

    let refusal = state
        .sizing
        .as_ref()
        .and_then(|sz| (!sz.error.is_empty()).then_some(sz.error.as_str()))
        .or(external_error);
    if let Some(err_text) = refusal {
        egui::Frame::new()
            .inner_margin(egui::Margin {
                left: 26,
                right: 10,
                top: 0,
                bottom: 3,
            })
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new(err_text)
                        .font(egui::FontId::proportional(11.0))
                        .color(REFUSED_COLOR),
                );
            });
    }
}

fn draw_numeric_size_box(
    ui: &mut egui::Ui,
    field_id: egui::Id,
    text: &mut String,
    focused: bool,
) -> egui::Response {
    let border = if focused {
        FIELD_FOCUS_BORDER
    } else {
        BORDER_COLOR
    };
    let inner = egui::Frame::new()
        .fill(FIELD_BG)
        .stroke(egui::Stroke::new(1.0, border))
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(5, 1))
        .show(ui, |ui| {
            ui.add(
                egui::TextEdit::singleline(text)
                    .id(field_id)
                    .frame(egui::Frame::NONE)
                    .horizontal_align(egui::Align::Max)
                    .font(egui::FontId::monospace(12.0))
                    .text_color(CHIP_ON_TEXT)
                    .desired_width(42.0),
            )
        });
    inner.inner
}

#[cfg(test)]
mod tests {
    use wall_core::geom::Point;
    use wall_core::input::Platform;
    use wall_core::menu::{MenuTarget, TerminalPart};

    use super::super::test_support::{key_down, make_raw_input, run_frame, sample_wall_state};
    use super::super::{ContextMenuInput, ContextMenuState, OpenContextMenu};

    #[test]
    fn rename_inline_field_submits_trimmed_name_and_empty_restores_default() {
        let wall_state = sample_wall_state();
        let open = OpenContextMenu::from_wall(
            MenuTarget::Group {
                id: "g1".to_owned(),
            },
            Point::new(40.0, 40.0),
            &wall_state,
            &wall_state.config,
            Platform::Mac,
        );
        let input = ContextMenuInput {
            open: Some(open),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let mut state = ContextMenuState::default();

        // Navigate to row 2 ("rename…", after "frame" and "maximize") and
        // press Enter to open inline field.
        let (_, out0, _) = run_frame(
            &ctx,
            &mut state,
            &input,
            make_raw_input(
                (800.0, 600.0),
                0.0,
                vec![
                    key_down(egui::Key::ArrowDown),
                    key_down(egui::Key::ArrowDown),
                    key_down(egui::Key::ArrowDown),
                    key_down(egui::Key::Enter),
                ],
            ),
        );
        assert!(out0.is_empty());
        assert!(state.is_renaming());

        // Replace text with a multi-word name and press Enter.
        state.renaming.as_mut().unwrap().text = "  my workers  ".to_owned();
        let (_, out1, _) = run_frame(
            &ctx,
            &mut state,
            &input,
            make_raw_input((800.0, 600.0), 0.05, vec![key_down(egui::Key::Enter)]),
        );
        assert_eq!(
            out1,
            vec!["wall.group.rename g1 \"my workers\"", "wall.menu close"]
        );

        // Re-enter rename, clear text, press Enter -> bare verb without trailing empty arg.
        let _ = run_frame(
            &ctx,
            &mut state,
            &input,
            make_raw_input((800.0, 600.0), 0.1, vec![key_down(egui::Key::Enter)]),
        );
        state.renaming.as_mut().unwrap().text = "   ".to_owned();
        let (_, out2, _) = run_frame(
            &ctx,
            &mut state,
            &input,
            make_raw_input((800.0, 600.0), 0.15, vec![key_down(egui::Key::Enter)]),
        );
        assert_eq!(out2, vec!["wall.group.rename g1", "wall.menu close"]);
    }

    #[test]
    fn custom_size_validates_tabs_between_fields_and_esc_returns_to_chips() {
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
        let size_only = OpenContextMenu {
            items: open
                .items
                .into_iter()
                .filter(|it| it.id() == "size")
                .collect(),
            ..open
        };
        let input = ContextMenuInput {
            open: Some(size_only),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let mut state = ContextMenuState::default();

        // Highlight size row, step Left to wrap onto `custom…`, press Enter.
        let (_, out0, _) = run_frame(
            &ctx,
            &mut state,
            &input,
            make_raw_input(
                (800.0, 600.0),
                0.0,
                vec![
                    key_down(egui::Key::ArrowDown),
                    key_down(egui::Key::ArrowLeft),
                    key_down(egui::Key::Enter),
                ],
            ),
        );
        assert!(out0.is_empty());
        assert!(state.is_sizing());

        // Invalid cols ("0") refuses without closing.
        state.sizing.as_mut().unwrap().cols = "0".to_owned();
        let (_, out_bad, _) = run_frame(
            &ctx,
            &mut state,
            &input,
            make_raw_input((800.0, 600.0), 0.05, vec![key_down(egui::Key::Enter)]),
        );
        assert!(out_bad.is_empty());
        assert_eq!(state.sizing.as_ref().unwrap().error, "cols: at least 1");

        // Escape exits sizing back to chips without closing; a second Escape closes.
        let (_, out_back, _) = run_frame(
            &ctx,
            &mut state,
            &input,
            make_raw_input((800.0, 600.0), 0.1, vec![key_down(egui::Key::Escape)]),
        );
        assert!(out_back.is_empty());
        assert!(!state.is_sizing());

        // Re-open custom size, clear both fields, type into cols, Tab to rows, type into rows, Enter!
        let _ = run_frame(
            &ctx,
            &mut state,
            &input,
            make_raw_input((800.0, 600.0), 0.15, vec![key_down(egui::Key::Enter)]),
        );
        state.sizing.as_mut().unwrap().cols.clear();
        state.sizing.as_mut().unwrap().rows.clear();
        let _ = run_frame(
            &ctx,
            &mut state,
            &input,
            make_raw_input(
                (800.0, 600.0),
                0.2,
                vec![egui::Event::Text("132".to_owned())],
            ),
        );
        let _ = run_frame(
            &ctx,
            &mut state,
            &input,
            make_raw_input((800.0, 600.0), 0.25, vec![key_down(egui::Key::Tab)]),
        );
        let (_, out_ok, _) = run_frame(
            &ctx,
            &mut state,
            &input,
            make_raw_input(
                (800.0, 600.0),
                0.3,
                vec![
                    egui::Event::Text("43".to_owned()),
                    key_down(egui::Key::Enter),
                ],
            ),
        );
        assert_eq!(out_ok, vec!["terminal.resize t1 132 43", "wall.menu close"]);
    }
}
