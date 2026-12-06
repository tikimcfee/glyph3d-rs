//! Settings list pane, individual setting rows, knob controls, size presets, and commit fields.

use wall_core::config::{default_knob_value, WallConfig};
use wall_core::settings::{KnobDef, KnobKind, KnobValue, SettingRow, SettingsView};

use crate::panels::parse_hex_rgb;

use crate::panels::theme::{BTN_ON_BG, FIELD_BG};

use super::super::{
    icon_btn, marked_layout_job, ChromeIcon, ACTIVE_ROW_BG, BORDER, BRIGHT, DESC_TEXT, ERR_RED,
    HEAD_BORDER, HOVER_ROW_BG, MUTED, OK_GREEN,
};
use super::logic::SectionPick;
use super::sections::draw_results_heading;
use super::state::{
    emit_config_edit, knob_field_id, search_input_id, SettingsInput, SettingsState,
};

/// The right-hand side: what is shown (a section's name, or what a search
/// found), then its settings, each a label, its one-line meaning and its
/// control.
pub(super) fn draw_settings(
    ui: &mut egui::Ui,
    view: &SettingsView<'_>,
    state: &mut SettingsState,
    input: &SettingsInput,
    moved_by_keys: bool,
    picked: &mut Option<SectionPick>,
    out: &mut Vec<String>,
) {
    let pane = ui.max_rect();
    let pane_w = pane.width();
    // Each section keeps its own place in its list.
    let scroll_salt = ("wall_settings_body", view.shown.unwrap_or("search"));
    egui::ScrollArea::vertical()
        .id_salt(scroll_salt)
        .max_height(pane.height())
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width(pane_w);
            ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);

            // ── What this is a list of ───────────────────────────────────────
            egui::Frame::NONE
                .inner_margin(egui::Margin {
                    left: 18,
                    right: 16,
                    top: 14,
                    bottom: 10,
                })
                .show(ui, |ui| {
                    ui.set_width((pane_w - 34.0).max(40.0));
                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                    let shown = view
                        .shown
                        .and_then(|id| view.sections.iter().find(|s| s.section.id == id));
                    match (view.searching, shown) {
                        (false, Some(entry)) => {
                            ui.label(
                                egui::RichText::new(entry.section.title)
                                    .font(egui::FontId::proportional(15.0))
                                    .color(BRIGHT),
                            );
                            ui.add_space(3.0);
                            ui.label(
                                egui::RichText::new(entry.section.subtitle)
                                    .font(egui::FontId::proportional(11.5))
                                    .color(MUTED),
                            );
                        }
                        (true, _) if view.matched == 0 => {
                            ui.label(
                                egui::RichText::new(format!(
                                    "no setting matches “{}”",
                                    state.query
                                ))
                                .font(egui::FontId::proportional(12.5))
                                .color(MUTED),
                            );
                        }
                        (true, Some(entry)) => {
                            ui.label(
                                egui::RichText::new(format!(
                                    "{} of {} matches for “{}”, in {}",
                                    view.rows.len(),
                                    view.matched,
                                    state.query,
                                    entry.section.title
                                ))
                                .font(egui::FontId::proportional(12.5))
                                .color(MUTED),
                            );
                        }
                        (true, None) => {
                            let noun = if view.matched == 1 {
                                "setting matches"
                            } else {
                                "settings match"
                            };
                            ui.label(
                                egui::RichText::new(format!(
                                    "{} {noun} “{}”",
                                    view.matched, state.query
                                ))
                                .font(egui::FontId::proportional(12.5))
                                .color(MUTED),
                            );
                        }
                        (false, None) => {}
                    }
                });

            for (my_idx, row) in view.rows.iter().enumerate() {
                // A search over every section says which section each run
                // of matches is in; a click on the name narrows to it.
                if view.searching && view.shown.is_none() && row.starts_section {
                    draw_results_heading(ui, pane_w, row, view, picked);
                } else {
                    let (line, _) =
                        ui.allocate_exact_size(egui::vec2(pane_w, 1.0), egui::Sense::hover());
                    ui.painter().hline(
                        (line.left() + 18.0)..=(line.right() - 16.0),
                        line.top(),
                        egui::Stroke::new(1.0, HEAD_BORDER),
                    );
                }
                let is_active = state.active == my_idx;
                let item_rect = draw_setting_row(ui, pane_w, row, is_active, state, input, out);

                if ui.rect_contains_pointer(item_rect)
                    && ui.input(|i| i.pointer.delta() != egui::Vec2::ZERO)
                {
                    state.active = my_idx;
                }
                if is_active
                    && (moved_by_keys || state.last_scrolled_key.as_deref() != Some(row.key))
                {
                    if moved_by_keys {
                        ui.scroll_to_rect(item_rect, None);
                    }
                    state.last_scrolled_key = Some(row.key.to_string());
                }
            }
            ui.add_space(10.0);
        });
}

/// One setting: its label and control on a line, its one-line meaning under
/// them, and (only when they are why a search found it) its long
/// description and key. Hovering the label shows all of it.
fn draw_setting_row(
    ui: &mut egui::Ui,
    pane_w: f32,
    row: &SettingRow<'_>,
    is_active: bool,
    state: &mut SettingsState,
    input: &SettingsInput,
    out: &mut Vec<String>,
) -> egui::Rect {
    let key = row.key;
    let is_dialled = input.dialled.contains(key);
    let current_val = input
        .config
        .get(key)
        .or_else(|| default_knob_value(key))
        .expect("every KNOBS entry has a default value");
    let refusal = input
        .refused
        .get(key)
        .or_else(|| state.refused.get(key))
        .cloned();
    let details = format!("{}\n\nwall.config {key}", row.def.description);

    egui::Frame::NONE
        .fill(if is_active {
            ACTIVE_ROW_BG
        } else {
            egui::Color32::TRANSPARENT
        })
        .inner_margin(egui::Margin {
            left: 18,
            right: 16,
            top: 9,
            bottom: 10,
        })
        .show(ui, |ui| {
            ui.set_width((pane_w - 34.0).max(40.0));
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
            ui.spacing_mut().item_spacing = egui::vec2(4.0, 3.0);

            // Label on the left, optional `↺` + control on the right.
            ui.horizontal(|ui| {
                ui.set_min_height(22.0);
                ui.label(marked_layout_job(
                    row.def.label,
                    &row.hits.label,
                    egui::FontId::proportional(13.0),
                    BRIGHT,
                ))
                .on_hover_text(&details);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(5.0, 0.0);
                    render_knob_control(ui, key, &row.def, &current_val, state, out);
                    if is_dialled
                        && icon_btn(
                            ui,
                            ("wall_settings_reset", key),
                            ChromeIcon::Reset,
                            false,
                            "back to the default",
                        )
                        .clicked()
                    {
                        state.drafts.remove(key);
                        emit_config_edit(key, "default", state, out);
                    }
                });
            });

            // What it does, in one line.
            ui.label(marked_layout_job(
                row.def.summary,
                &row.hits.summary,
                egui::FontId::proportional(11.5),
                DESC_TEXT,
            ))
            .on_hover_text(&details);

            // The sizes on offer, a click each; the field takes any other.
            if key == "newTerminalSize" {
                render_size_presets(ui, &input.config, &current_val, state, out);
            }

            // Why a search found it, when that is not in the two lines above.
            if !row.hits.description.is_empty() && row.hits.only_in_the_details() {
                ui.label(marked_layout_job(
                    row.def.description,
                    &row.hits.description,
                    egui::FontId::proportional(11.0),
                    MUTED,
                ));
            }
            if !row.hits.key.is_empty() {
                ui.label(marked_layout_job(
                    key,
                    &row.hits.key,
                    egui::FontId::monospace(10.5),
                    MUTED,
                ));
            }

            // Validation refusal, if any.
            if let Some(err_msg) = refusal {
                ui.label(
                    egui::RichText::new(err_msg)
                        .font(egui::FontId::proportional(11.0))
                        .color(ERR_RED),
                );
            }
        })
        .response
        .rect
}

/// Render the right-hand control for one knob (`Control` in `SettingsPanel.jsx`).
///
/// Note: called inside a `right_to_left` layout so the control sits flush right and any
/// unit suffix or colour swatch lines up cleanly.
fn render_knob_control(
    ui: &mut egui::Ui,
    key: &str,
    def: &KnobDef,
    value: &KnobValue,
    state: &mut SettingsState,
    out: &mut Vec<String>,
) {
    match def.kind {
        KnobKind::Bool => {
            let on = value.as_bool().unwrap_or(false);
            let (_id, rect) = ui.allocate_space(egui::vec2(30.0, 16.0));
            state.control_rects.insert(key.to_string(), rect);
            let resp = ui
                .interact(
                    rect,
                    ui.make_persistent_id(("wall_settings_bool", key)),
                    egui::Sense::click(),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            if ui.is_rect_visible(rect) {
                let (bg, border, dot_col, dot_x) = if on {
                    (
                        egui::Color32::from_rgb(0x1d, 0x3a, 0x2b),
                        egui::Color32::from_rgb(0x2f, 0x6b, 0x4b),
                        OK_GREEN,
                        rect.left() + 21.0,
                    )
                } else {
                    (
                        egui::Color32::from_rgb(0x1a, 0x1f, 0x2a),
                        BORDER,
                        MUTED,
                        rect.left() + 8.0,
                    )
                };
                ui.painter()
                    .rect_filled(rect, egui::CornerRadius::same(8), bg);
                ui.painter().rect_stroke(
                    rect,
                    egui::CornerRadius::same(8),
                    egui::Stroke::new(1.0, border),
                    egui::StrokeKind::Inside,
                );
                ui.painter()
                    .circle_filled(egui::pos2(dot_x, rect.center().y), 5.0, dot_col);
            }
            if resp.clicked() {
                emit_config_edit(key, if !on { "true" } else { "false" }, state, out);
            }
        }
        KnobKind::Enum { options } => {
            let cur = value.as_str().unwrap_or("");
            // Reverse iterate because parent layout is right-to-left, keeping options in declaration order left-to-right.
            for &opt in options.iter().rev() {
                let is_on = opt == cur;
                let galley = ui.painter().layout_no_wrap(
                    opt.to_string(),
                    egui::FontId::proportional(11.5),
                    if is_on { BRIGHT } else { DESC_TEXT },
                );
                let btn_w = (galley.size().x + 12.0).max(24.0);
                let (_id, rect) = ui.allocate_space(egui::vec2(btn_w, 18.0));
                let resp = ui
                    .interact(
                        rect,
                        ui.make_persistent_id(("wall_settings_enum", key, opt)),
                        egui::Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                if ui.is_rect_visible(rect) {
                    if is_on {
                        ui.painter()
                            .rect_filled(rect, egui::CornerRadius::same(4), BTN_ON_BG);
                    } else if resp.hovered() {
                        ui.painter()
                            .rect_filled(rect, egui::CornerRadius::same(4), HOVER_ROW_BG);
                    }
                    ui.painter().galley(
                        egui::pos2(
                            rect.center().x - galley.size().x * 0.5,
                            rect.center().y - galley.size().y * 0.5,
                        ),
                        galley,
                        if is_on || resp.hovered() {
                            BRIGHT
                        } else {
                            DESC_TEXT
                        },
                    );
                }
                if resp.clicked() {
                    emit_config_edit(key, opt, state, out);
                }
            }
        }
        KnobKind::Color => {
            let val_str = value.to_string();
            render_commit_field(ui, key, &val_str, 70.0, None, false, state, out);
            let mut rgb = parse_hex_rgb(&val_str).unwrap_or([0x18, 0x1c, 0x26]);
            let swatch_resp = ui.color_edit_button_srgb(&mut rgb);
            if ui.is_rect_visible(swatch_resp.rect) {
                ui.painter().rect_stroke(
                    swatch_resp.rect,
                    egui::CornerRadius::same(3),
                    egui::Stroke::new(1.0, BORDER),
                    egui::StrokeKind::Outside,
                );
            }
            if swatch_resp.changed() {
                let hex = format!("#{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2]);
                if !hex.eq_ignore_ascii_case(&val_str) {
                    state.drafts.remove(key);
                    emit_config_edit(key, &hex, state, out);
                }
            }
        }
        KnobKind::Text { .. } => {
            let val_str = value.to_string();
            render_commit_field(ui, key, &val_str, 150.0, Some("(none)"), false, state, out);
        }
        KnobKind::Number { unit, .. } => {
            if let Some(u) = unit {
                ui.label(
                    egui::RichText::new(u)
                        .font(egui::FontId::proportional(10.5))
                        .color(MUTED),
                );
            }
            let val_str = value.to_string();
            render_commit_field(ui, key, &val_str, 64.0, None, true, state, out);
        }
    }
}

/// The `newTerminalSize` knob's presets as a row of chips
/// ([`WallConfig::new_terminal_size_presets`]): the lit one is the size in
/// force, a click on another emits `wall.config newTerminalSize <it>`. Each
/// chip's rectangle is recorded as `newTerminalSize@<size>`.
fn render_size_presets(
    ui: &mut egui::Ui,
    config: &WallConfig,
    value: &KnobValue,
    state: &mut SettingsState,
    out: &mut Vec<String>,
) {
    const KEY: &str = "newTerminalSize";
    let current = value.as_str().unwrap_or("");
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(4.0, 3.0);
        for size in config.new_terminal_size_presets() {
            let is_on = size == current;
            let galley = ui.painter().layout_no_wrap(
                size.clone(),
                egui::FontId::monospace(11.5),
                if is_on { BRIGHT } else { DESC_TEXT },
            );
            let (_id, rect) =
                ui.allocate_space(egui::vec2((galley.size().x + 12.0).max(24.0), 18.0));
            state.control_rects.insert(format!("{KEY}@{size}"), rect);
            let resp = ui
                .interact(
                    rect,
                    ui.make_persistent_id(("wall_settings_size_preset", size.as_str())),
                    egui::Sense::click(),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            if ui.is_rect_visible(rect) {
                if is_on {
                    ui.painter()
                        .rect_filled(rect, egui::CornerRadius::same(4), BTN_ON_BG);
                } else if resp.hovered() {
                    ui.painter()
                        .rect_filled(rect, egui::CornerRadius::same(4), HOVER_ROW_BG);
                } else {
                    ui.painter().rect_stroke(
                        rect,
                        egui::CornerRadius::same(4),
                        egui::Stroke::new(1.0, BORDER),
                        egui::StrokeKind::Inside,
                    );
                }
                ui.painter().galley(
                    egui::pos2(
                        rect.center().x - galley.size().x * 0.5,
                        rect.center().y - galley.size().y * 0.5,
                    ),
                    galley,
                    if is_on || resp.hovered() {
                        BRIGHT
                    } else {
                        DESC_TEXT
                    },
                );
            }
            if resp.clicked() && !is_on {
                state.drafts.remove(KEY);
                emit_config_edit(KEY, &size, state, out);
            }
        }
    });
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal commit-on-enter/blur text input shared across Color, Text, and Number knobs"
)]
fn render_commit_field(
    ui: &mut egui::Ui,
    key: &str,
    committed_val: &str,
    box_width: f32,
    placeholder: Option<&str>,
    align_right: bool,
    state: &mut SettingsState,
    out: &mut Vec<String>,
) {
    let field_id = knob_field_id(key);
    let select_all_now = state.focus_field.as_deref() == Some(key);
    if select_all_now {
        state.focus_field = None;
        state
            .drafts
            .insert(key.to_string(), committed_val.to_string());
        ui.memory_mut(|m| m.request_focus(field_id));
    }

    let had_focus = ui.memory(|m| m.has_focus(field_id));
    let mut enter_pressed = false;
    let mut escape_pressed = false;
    if had_focus {
        ui.input_mut(|i| {
            enter_pressed = i.consume_key(egui::Modifiers::NONE, egui::Key::Enter);
            escape_pressed = i.consume_key(egui::Modifiers::NONE, egui::Key::Escape);
        });
    }

    if escape_pressed {
        state.drafts.remove(key);
        state.focus_search = true;
        ui.memory_mut(|m| m.request_focus(search_input_id()));
    }

    let mut buf = state
        .drafts
        .get(key)
        .cloned()
        .unwrap_or_else(|| committed_val.to_string());

    let frame = egui::Frame::NONE
        .fill(FIELD_BG)
        .stroke(egui::Stroke::new(1.0, BORDER))
        .corner_radius(egui::CornerRadius::same(4))
        .inner_margin(egui::Margin::symmetric(5, 2));

    let inner = frame.show(ui, |ui| {
        ui.set_width((box_width - 12.0).max(24.0));
        let mut edit = egui::TextEdit::singleline(&mut buf)
            .id(field_id)
            .frame(egui::Frame::NONE)
            .font(egui::FontId::monospace(12.0))
            .text_color(BRIGHT)
            .desired_width(f32::INFINITY);
        if align_right {
            edit = edit.horizontal_align(egui::Align::Max);
        }
        if let Some(hint) = placeholder {
            edit = edit.hint_text(
                egui::RichText::new(hint)
                    .font(egui::FontId::monospace(12.0))
                    .color(MUTED),
            );
        }
        edit.show(ui)
    });
    state
        .control_rects
        .insert(key.to_string(), inner.response.rect);
    let mut output = inner.inner;

    if select_all_now {
        let char_count = buf.chars().count();
        output
            .state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::two(
                egui::text::CCursor::new(0),
                egui::text::CCursor::new(char_count),
            )));
        output.state.store(ui.ctx(), output.response.id);
    }

    let is_focused = ui.memory(|m| m.has_focus(field_id));
    if !escape_pressed {
        if enter_pressed {
            state.drafts.remove(key);
            if buf != committed_val {
                emit_config_edit(key, &buf, state, out);
            }
            state.focus_search = true;
            ui.memory_mut(|m| m.request_focus(search_input_id()));
        } else if is_focused {
            state.drafts.insert(key.to_string(), buf);
        } else if output.response.lost_focus() {
            let final_draft = state.drafts.remove(key).unwrap_or(buf);
            if final_draft != committed_val {
                emit_config_edit(key, &final_draft, state, out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use wall_core::store::PanelSide;

    use super::super::test_support::{key_press, open_input, run_frame};
    use super::super::{SettingsInput, SettingsState};

    #[test]
    fn typing_query_and_pressing_enter_toggles_bool_and_steps_enum() {
        let ctx = egui::Context::default();
        let mut state = SettingsState::default();
        let mut input = open_input();

        // Frame 1: open panel so search takes focus.
        run_frame(&ctx, Vec::new(), (1280.0, 800.0), &mut state, &input);

        // Type "snap crossing" (uniquely matching `snap`: "puts its top-left corner on a grid crossing")
        // and press Enter: default `snap` is `true`, so Enter emits `wall.config snap false`.
        let (out, _) = run_frame(
            &ctx,
            vec![
                egui::Event::Text("snap crossing".to_string()),
                key_press(egui::Key::Enter),
            ],
            (1280.0, 800.0),
            &mut state,
            &input,
        );
        assert_eq!(state.query, "snap crossing");
        assert_eq!(out, vec!["wall.config snap false"]);

        // Clear and search "groupLayout", then press Enter to step from default `tile` to `freeform`.
        state.query.clear();
        let (out_enum, _) = run_frame(
            &ctx,
            vec![
                egui::Event::Text("groupLayout".to_string()),
                key_press(egui::Key::Enter),
            ],
            (1280.0, 800.0),
            &mut state,
            &input,
        );
        assert_eq!(out_enum, vec!["wall.config groupLayout freeform"]);

        // ArrowDown navigation across matching knobs ("major" matches gridMajorEvery, gridMinPx, gridMajorColor).
        state.query.clear();
        run_frame(
            &ctx,
            vec![egui::Event::Text("major".to_string())],
            (1280.0, 800.0),
            &mut state,
            &input,
        );
        assert_eq!(state.active, 0);
        run_frame(
            &ctx,
            vec![key_press(egui::Key::ArrowDown)],
            (1280.0, 800.0),
            &mut state,
            &input,
        );
        assert_eq!(state.active, 1);

        // Flip `input.config.snap = false` and verify Enter emits `wall.config snap true`.
        input.config.snap = false;
        state.query = "snap crossing".to_string();
        state.active = 0;
        let (out_true, _) = run_frame(
            &ctx,
            vec![key_press(egui::Key::Enter)],
            (1280.0, 800.0),
            &mut state,
            &input,
        );
        assert_eq!(out_true, vec!["wall.config snap true"]);
    }

    #[test]
    fn new_terminal_size_offers_its_presets_and_a_click_dials_one() {
        let ctx = egui::Context::default();
        let mut state = SettingsState::default();
        let mut input = open_input();
        input.placement.side = PanelSide::Left;
        input.dock_rect = Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(380.0, 900.0),
        ));
        state.query = "newTerminalSize".to_string();
        run_frame(&ctx, Vec::new(), (1280.0, 900.0), &mut state, &input);
        run_frame(&ctx, Vec::new(), (1280.0, 900.0), &mut state, &input);
        assert_eq!(state.visible_count, 1);

        // The default, then the menu's sizes, each a chip; and the field.
        for size in ["100x30", "80x24", "120x36", "160x48"] {
            assert!(
                state
                    .control_rects
                    .contains_key(&format!("newTerminalSize@{size}")),
                "no chip for {size}: {:?}",
                state.control_rects.keys().collect::<Vec<_>>()
            );
        }
        assert!(state.control_rects.contains_key("newTerminalSize"));

        let click =
            |ctx: &egui::Context, pos: egui::Pos2, st: &mut SettingsState, inp: &SettingsInput| {
                let (mut out, _) = run_frame(
                    ctx,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed: true,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    (1280.0, 900.0),
                    st,
                    inp,
                );
                let (mut released, _) = run_frame(
                    ctx,
                    vec![egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    }],
                    (1280.0, 900.0),
                    st,
                    inp,
                );
                out.append(&mut released);
                out
            };

        let chip = state.control_rects["newTerminalSize@120x36"].center();
        assert_eq!(
            click(&ctx, chip, &mut state, &input),
            vec!["wall.config newTerminalSize 120x36"]
        );

        // The size in force is lit, and a click on it asks for nothing.
        input.config.new_terminal_size = "120x36".to_string();
        run_frame(&ctx, Vec::new(), (1280.0, 900.0), &mut state, &input);
        let lit = state.control_rects["newTerminalSize@120x36"].center();
        assert!(click(&ctx, lit, &mut state, &input).is_empty());

        // A size that is no preset has no chip of its own: it is the field's.
        input.config.new_terminal_size = "132x43".to_string();
        input.config.menu_sizes = "80x24".to_string();
        run_frame(&ctx, Vec::new(), (1280.0, 900.0), &mut state, &input);
        let mut chips: Vec<&str> = state
            .control_rects
            .keys()
            .filter_map(|k| k.strip_prefix("newTerminalSize@"))
            .collect();
        chips.sort_unstable();
        assert_eq!(chips, vec!["100x30", "80x24"]);
    }

    #[test]
    fn native_settings_hides_browser_only_knobs_and_surfaces_live_renderer_knobs() {
        let ctx = egui::Context::default();
        let mut state = SettingsState::default();
        let input = open_input();

        // Browser-only / dead-live knobs stay in WallConfig for browser import round-trip,
        // but must not appear in the native Settings panel.
        for hidden in ["renderLoop", "traceInput", "menuHint"] {
            assert!(
                wall_core::config::WallConfig::default()
                    .get(hidden)
                    .is_some(),
                "{hidden} must remain in WallConfig for store/import compatibility"
            );
            state.query = hidden.to_string();
            let (_, texts) = run_frame(&ctx, Vec::new(), (1280.0, 800.0), &mut state, &input);
            assert_eq!(
                state.visible_count, 0,
                "{hidden} should be hidden in native Settings"
            );
            assert!(
                texts.iter().any(|t| t.contains("no setting matches")),
                "expected empty match for hidden knob {hidden}, got {texts:?}"
            );
        }

        // Newly promoted live renderer knobs appear and search cleanly.
        for live in ["panelOpacity", "greekPx", "cursorBlinkMs"] {
            state.query = live.to_string();
            let (_, texts) = run_frame(&ctx, Vec::new(), (1280.0, 800.0), &mut state, &input);
            assert!(
                state.visible_count >= 1,
                "{live} should appear in native Settings (texts={texts:?})"
            );
        }
    }
}
