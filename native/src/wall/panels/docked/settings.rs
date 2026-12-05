//! The settings window (2026-11-27; `wall/SettingsPanel.jsx` was one folding column).
//!
//! Search across the top, above everything; a list of sections down the
//! left; the chosen section's settings on the right, each a plain label, one
//! line saying what it does, and its control. A search reads every section
//! and says which section each match is in; a click on a section narrows the
//! results to it. Narrower than `TWO_PANE_MIN_W` (docked, until its edge is
//! dragged), the sections are a row of chips above the settings.
//!
//! What is shown for a query and a section is `wall_core::settings::settings_view`;
//! this module orchestrates it and sends `wall.config <key> <value>`, `wall.settings
//! section <id>` and the panel verbs (`wall.settings close|left|…`).

mod controls;
mod logic;
mod sections;
mod state;

pub use logic::ALL_RESULTS;
pub use state::{SettingsInput, SettingsPanelInput, SettingsPanelViewState, SettingsState};

use wall_core::chord::chord_label;
use wall_core::dock::PanelKind;
use wall_core::settings::step_section;
use wall_core::store::PanelSide;

use super::super::resize::{self, ResizeSpec};
use super::{
    panel_viewport_rect, resolve_panel_box, settings_panel_bg, BORDER, BRIGHT, FIELD_BG,
    HEAD_BORDER, MUTED,
};
use controls::draw_settings;
use logic::{SectionPick, SECTION_LIST_W, TWO_PANE_MIN_W};
use sections::{draw_header, draw_section_chips, draw_section_list};
use state::{
    activate_knob, current_view, is_close_settings_chord, knob_field_id, pick_section,
    search_input_id,
};

/// Draw the settings window: the search, the section list, and the settings
/// of one section or of the search (`wall_core::settings::settings_view`).
///
/// Returns `true` when the window wants keyboard input this frame (also stored on
/// [`SettingsState::wants_keyboard`]).
pub fn show(
    ctx: &egui::Context,
    state: &mut SettingsState,
    input: &SettingsInput,
    out: &mut Vec<String>,
) -> bool {
    state.control_rects.clear();
    state.section_rects.clear();
    if !input.placement.open {
        state.was_open = false;
        state.wants_keyboard = false;
        state.blurred = false;
        state.head_drag.drag_at = None;
        state.focus_field = None;
        state.focus_search = false;
        state.last_rect = None;
        state.header_drag_rect = None;
        state.visible_count = 0;
        state.shown_section = None;
        state.scope = None;
        state.chosen = None;
        state.resize.reset();
        return false;
    }

    if !state.was_open {
        state.was_open = true;
        state.focus_search = true;
        state.blurred = false;
    }
    if state.focus_search || state.focus_field.is_some() {
        state.blurred = false;
    }
    state.wants_keyboard = !state.blurred;

    // Close chord (`⌘,` on macOS, `Ctrl+Alt+,` on Linux/Windows) closes from anywhere in the window.
    if ctx.input(|i| is_close_settings_chord(i, input.platform)) {
        ctx.input_mut(|i| {
            i.events.retain(|ev| {
                !matches!(
                    ev,
                    egui::Event::Key {
                        key: egui::Key::Comma,
                        pressed: true,
                        ..
                    }
                )
            });
        });
        out.push("wall.settings close".to_string());
        return true;
    }

    let viewport = panel_viewport_rect(ctx);
    let side = input.placement.side;
    let limits = PanelKind::Settings.limits();
    let (mut origin, width, mut max_height) = resolve_panel_box(
        viewport,
        side,
        input.dock_rect,
        input.placement.float,
        &state.head_drag,
        match side {
            PanelSide::Float => resize::float_width(
                &state.resize,
                &input.placement.size,
                limits.float_default_width as f32,
                viewport,
            ),
            PanelSide::Left | PanelSide::Right => limits.dock_default as f32,
        },
    );
    // The height the window is held to: the viewport's when docked; when
    // floating, the one set on it, else its own (a window that kept to its
    // contents would jump as the sections changed).
    let held_height = match side {
        PanelSide::Float => resize::float_height(&state.resize, &input.placement.size, viewport)
            .or(limits.float_default_height.map(|h| h as f32)),
        PanelSide::Left | PanelSide::Right => Some(max_height),
    };
    if side == PanelSide::Float {
        if let Some(h) = held_height {
            max_height = h.min((viewport.height() - 32.0).max(96.0));
        }
        // Until it has been put somewhere it opens in the middle, under the topbar.
        if input.placement.float.is_none() && state.head_drag.drag_at.is_none() {
            origin = egui::pos2(
                (viewport.center().x - width * 0.5).max(viewport.left() + 8.0),
                (viewport.top() + (viewport.height() - max_height) * 0.4)
                    .max(viewport.top() + 46.0),
            );
        }
        if let Some(at) = resize::float_origin(&state.resize) {
            origin = at;
        }
        // Its bottom edge stays in the window, wherever it was put.
        max_height = max_height.min(resize::room_below(origin.y, viewport));
    }
    // A floating panel has a 1 px border, drawn outside what it holds: the
    // size set on it is the box with its border, so what it holds is that
    // much smaller (a drag would otherwise grow it 2 px on every release).
    let rim = if side == PanelSide::Float {
        resize::FLOAT_RIM_PX
    } else {
        0.0
    };
    let width = width - 2.0 * rim;
    let max_height = max_height - 2.0 * rim;

    let panel_frame = match side {
        PanelSide::Float => egui::Frame::NONE
            .fill(settings_panel_bg())
            .corner_radius(ctx.global_style().visuals.window_corner_radius)
            .stroke(egui::Stroke::new(1.0, BORDER))
            .shadow(egui::Shadow {
                offset: [0, 8],
                blur: 24,
                spread: 0,
                color: egui::Color32::from_black_alpha(115),
            }),
        PanelSide::Left | PanelSide::Right => egui::Frame::NONE.fill(settings_panel_bg()),
    };
    let close_title = format!("close ({})", chord_label(input.platform, &[","], false));

    egui::Area::new(egui::Id::new("wall_settings_panel"))
        .fixed_pos(origin)
        .order(egui::Order::Foreground)
        .constrain(false)
        // No fade: the wall draws on demand, and a window caught part-way
        // in is a faint one until something else redraws it.
        .fade_in(false)
        .show(ctx, |ui| {
            if ui.is_sizing_pass() {
                ui.ctx().request_discard("wall_settings initial sizing");
            }
            let frame_resp = panel_frame.show(ui, |ui| {
                ui.set_width(width);
                if held_height.is_some() {
                    ui.set_min_height(max_height);
                }
                ui.set_max_height(max_height);
                ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
                let panel_top = ui.cursor().top();

                draw_header(ui, state, side, origin, width, &close_title, out);

                // ── Search, above everything, and the keys it leaves the list ──
                let search_id = search_input_id();
                if state.focus_search {
                    ui.memory_mut(|m| m.request_focus(search_id));
                    state.focus_search = false;
                }
                let any_field_focused = state.focus_field.is_some()
                    || ui.memory(|m| {
                        wall_core::settings::KNOBS
                            .iter()
                            .any(|(k, _)| m.has_focus(knob_field_id(k)))
                    });

                let mut pressed_down = false;
                let mut pressed_up = false;
                let mut pressed_enter = false;
                let mut pressed_escape = false;
                let mut section_step = 0;
                if ui.memory(|m| m.has_focus(search_id)) || any_field_focused {
                    state.blurred = false;
                    state.wants_keyboard = true;
                }
                if !any_field_focused && !state.blurred {
                    // Keep search focused while active when no knob field is being edited.
                    if !ui.memory(|m| m.has_focus(search_id)) {
                        ui.memory_mut(|m| m.request_focus(search_id));
                    }
                    ui.input_mut(|i| {
                        pressed_down = i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown);
                        pressed_up = i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp);
                        pressed_enter = i.consume_key(egui::Modifiers::NONE, egui::Key::Enter);
                        pressed_escape = i.consume_key(egui::Modifiers::NONE, egui::Key::Escape);
                        if i.consume_key(egui::Modifiers::NONE, egui::Key::PageDown) {
                            section_step = 1;
                        }
                        if i.consume_key(egui::Modifiers::NONE, egui::Key::PageUp) {
                            section_step = -1;
                        }
                    });
                }

                let prev_query = state.query.clone();
                egui::Frame::NONE
                    .inner_margin(egui::Margin {
                        left: 12,
                        right: 12,
                        top: 10,
                        bottom: 10,
                    })
                    .show(ui, |ui| {
                        let field_frame = egui::Frame::NONE
                            .fill(FIELD_BG)
                            .stroke(egui::Stroke::new(1.0, BORDER))
                            .corner_radius(egui::CornerRadius::same(5))
                            .inner_margin(egui::Margin::symmetric(9, 7));
                        field_frame.show(ui, |ui| {
                            ui.set_width((width - 44.0).max(40.0));
                            ui.add(
                                egui::TextEdit::singleline(&mut state.query)
                                    .id(search_id)
                                    .frame(egui::Frame::NONE)
                                    .font(egui::FontId::monospace(13.0))
                                    .text_color(BRIGHT)
                                    .hint_text(
                                        egui::RichText::new("search settings…")
                                            .font(egui::FontId::monospace(13.0))
                                            .color(MUTED),
                                    )
                                    .desired_width(f32::INFINITY),
                            );
                        });
                    });
                let search_bottom = ui.cursor().top();
                ui.painter().hline(
                    ui.max_rect().x_range(),
                    search_bottom,
                    egui::Stroke::new(1.0, HEAD_BORDER),
                );

                // Escape clears a search first, and closes the window only
                // when there is none.
                if pressed_escape {
                    if state.query.is_empty() {
                        out.push("wall.settings close".to_string());
                    } else {
                        state.query.clear();
                        ui.memory_mut(|m| m.request_focus(search_id));
                    }
                }
                let was_searching = !prev_query.trim().is_empty();
                if state.query != prev_query {
                    state.active = 0;
                    // A search that ends narrowed to one section leaves the
                    // window in that section.
                    if state.query.trim().is_empty() && was_searching {
                        if let Some(id) = state.scope.take() {
                            state.choose_section(input.placement.section.as_deref(), &id, out);
                        }
                    }
                    state.scope = None;
                }

                // ── What the window shows ────────────────────────────────────
                let searching = !state.query.trim().is_empty();
                let mut view = current_view(state, input, searching);
                if section_step != 0 {
                    if let Some(id) = step_section(&view, section_step) {
                        if view.shown != Some(id) {
                            pick_section(state, input, searching, SectionPick::Section(id), out);
                            view = current_view(state, input, searching);
                        }
                    }
                }
                state.visible_count = view.rows.len();
                state.shown_section = view.shown.map(str::to_string);

                let mut at = state.active.min(view.rows.len().saturating_sub(1));
                let mut moved_by_keys = false;
                if pressed_down && !view.rows.is_empty() {
                    at = (at + 1).min(view.rows.len() - 1);
                    moved_by_keys = true;
                } else if pressed_up {
                    at = at.saturating_sub(1);
                    moved_by_keys = true;
                }
                state.active = at;
                if pressed_enter {
                    if let Some(row) = view.rows.get(at) {
                        activate_knob(row.key, &row.def, &input.config, state, out);
                    }
                }

                // ── Sections beside (or above) the settings ──────────────────
                let body_h = (panel_top + max_height - ui.cursor().top()).max(60.0);
                let (body_rect, _) =
                    ui.allocate_exact_size(egui::vec2(width, body_h), egui::Sense::hover());
                let mut picked: Option<SectionPick> = None;
                let detail_rect = if width >= TWO_PANE_MIN_W {
                    let list_rect = egui::Rect::from_min_size(
                        body_rect.min,
                        egui::vec2(SECTION_LIST_W, body_rect.height()),
                    );
                    ui.painter().vline(
                        list_rect.right(),
                        body_rect.y_range(),
                        egui::Stroke::new(1.0, HEAD_BORDER),
                    );
                    let mut list_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(list_rect)
                            .layout(egui::Layout::top_down(egui::Align::Min)),
                    );
                    list_ui.set_clip_rect(list_rect.intersect(ui.clip_rect()));
                    draw_section_list(&mut list_ui, &view, state, &mut picked);
                    egui::Rect::from_min_max(
                        egui::pos2(list_rect.right() + 1.0, body_rect.top()),
                        body_rect.max,
                    )
                } else {
                    let mut chips_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(body_rect)
                            .layout(egui::Layout::top_down(egui::Align::Min)),
                    );
                    let used = draw_section_chips(&mut chips_ui, &view, state, &mut picked);
                    egui::Rect::from_min_max(
                        egui::pos2(
                            body_rect.left(),
                            (body_rect.top() + used).min(body_rect.bottom()),
                        ),
                        body_rect.max,
                    )
                };

                let mut detail_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(detail_rect)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                );
                detail_ui.set_clip_rect(detail_rect.intersect(ui.clip_rect()));
                draw_settings(
                    &mut detail_ui,
                    &view,
                    state,
                    input,
                    moved_by_keys,
                    &mut picked,
                    out,
                );

                if let Some(pick) = picked {
                    pick_section(state, input, searching, pick, out);
                }
            });

            // Docked inner border (`borderRight` on left dock, `borderLeft` on right dock).
            let r = frame_resp.response.rect;
            state.last_rect = Some(r);
            match side {
                PanelSide::Left => {
                    ui.painter().line_segment(
                        [
                            egui::pos2(r.right(), r.top()),
                            egui::pos2(r.right(), r.bottom()),
                        ],
                        egui::Stroke::new(1.0, BORDER),
                    );
                }
                PanelSide::Right => {
                    ui.painter().line_segment(
                        [
                            egui::pos2(r.left(), r.top()),
                            egui::pos2(r.left(), r.bottom()),
                        ],
                        egui::Stroke::new(1.0, BORDER),
                    );
                }
                PanelSide::Float => {}
            }

            // The edges that resize it.
            resize::grips(
                ui,
                &mut state.resize,
                &ResizeSpec {
                    verb: "wall.settings",
                    side,
                    rect: r,
                    limits,
                    viewport,
                    centered: false,
                },
                out,
            );
        });

    true
}

#[cfg(test)]
mod test_support {
    use super::logic::NATIVE_HIDDEN_KNOBS;
    use super::{show, SettingsInput, SettingsState};

    pub(super) fn open_input() -> SettingsInput {
        let mut input = SettingsInput::default();
        input.placement.open = true;
        input
    }

    pub(super) fn run_frame(
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        viewport: (f32, f32),
        state: &mut SettingsState,
        input: &SettingsInput,
    ) -> (Vec<String>, Vec<String>) {
        let mut out = Vec::new();
        let screen_rect = Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(viewport.0, viewport.1),
        ));
        let had_no_events = events.is_empty();
        let mut full = crate::wall::ui::headless_pass(
            ctx,
            egui::RawInput {
                screen_rect,
                events,
                ..Default::default()
            },
            |root_ui| {
                show(root_ui.ctx(), state, input, &mut out);
            },
        );
        // Brand-new `egui::Area`s run a sizing pass on their first frame; settle it on zero-event inspection frames.
        if had_no_events && input.placement.open {
            full = crate::wall::ui::headless_pass(
                ctx,
                egui::RawInput {
                    screen_rect,
                    ..Default::default()
                },
                |root_ui| {
                    show(root_ui.ctx(), state, input, &mut out);
                },
            );
        }
        let texts = collect_shape_texts(&full.shapes);
        (out, texts)
    }

    fn collect_shape_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
        let mut out = Vec::new();
        fn walk(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
            match shape {
                egui::epaint::Shape::Text(t) => out.push(t.galley.text().to_string()),
                egui::epaint::Shape::Vec(v) => {
                    for s in v {
                        walk(s, out);
                    }
                }
                _ => {}
            }
        }
        for cs in shapes {
            walk(&cs.shape, &mut out);
        }
        out
    }

    pub(super) fn key_press(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    pub(super) fn click(
        ctx: &egui::Context,
        pos: egui::Pos2,
        viewport: (f32, f32),
        state: &mut SettingsState,
        input: &SettingsInput,
    ) -> Vec<String> {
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
            viewport,
            state,
            input,
        );
        let (mut released, _) = run_frame(
            ctx,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            viewport,
            state,
            input,
        );
        out.append(&mut released);
        out
    }

    pub(super) fn knobs_in(section: &str) -> Vec<&'static str> {
        wall_core::settings::KNOBS
            .iter()
            .filter(|(k, d)| d.section == section && !NATIVE_HIDDEN_KNOBS.contains(k))
            .map(|(k, _)| *k)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use wall_core::store::PanelSide;

    use super::test_support::{key_press, open_input, run_frame};
    use super::{show, SettingsInput, SettingsState};

    #[test]
    fn settings_panel_lays_out_at_several_sizes_and_modes_without_panicking() {
        let ctx = egui::Context::default();
        let mut state = SettingsState::default();
        let mut input = open_input();
        input.dialled.insert("snap".to_string());
        input.dialled.insert("background".to_string());

        for &(w, h) in &[(1600.0, 1000.0), (960.0, 640.0), (360.0, 260.0)] {
            for side in [PanelSide::Float, PanelSide::Left, PanelSide::Right] {
                input.placement.side = side;
                input.dock_rect = match side {
                    PanelSide::Left => Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(380.0_f32.min(w), h),
                    )),
                    PanelSide::Right => Some(egui::Rect::from_min_size(
                        egui::pos2((w - 380.0).max(0.0), 0.0),
                        egui::vec2(380.0_f32.min(w), h),
                    )),
                    PanelSide::Float => None,
                };
                let (out, texts) = run_frame(&ctx, Vec::new(), (w, h), &mut state, &input);
                assert!(out.is_empty());
                assert!(state.wants_keyboard());
                assert!(texts.iter().any(|t| t.contains("settings")));
            }
        }

        // Closed panel renders nothing and releases the keyboard.
        input.placement.open = false;
        let (out, texts) = run_frame(&ctx, Vec::new(), (1280.0, 800.0), &mut state, &input);
        assert!(out.is_empty());
        assert!(!state.wants_keyboard());
        assert!(texts.is_empty());
    }

    #[test]
    fn escape_clears_search_first_then_emits_close_and_empty_match_states_why() {
        let ctx = egui::Context::default();
        let mut state = SettingsState::default();
        let input = open_input();

        run_frame(&ctx, Vec::new(), (1280.0, 800.0), &mut state, &input);

        // Unmatched query draws explicit message instead of blank space.
        let (out, texts) = run_frame(
            &ctx,
            vec![egui::Event::Text("zebra".to_string())],
            (1280.0, 800.0),
            &mut state,
            &input,
        );
        assert!(out.is_empty());
        assert!(
            texts
                .iter()
                .any(|t| t.contains("no setting matches “zebra”")),
            "expected empty-search message in {texts:?}"
        );

        // First Escape clears the query without closing.
        let (out_clear, _) = run_frame(
            &ctx,
            vec![key_press(egui::Key::Escape)],
            (1280.0, 800.0),
            &mut state,
            &input,
        );
        assert!(out_clear.is_empty());
        assert_eq!(state.query, "");

        // Second Escape on empty query closes the panel.
        let (out_close, _) = run_frame(
            &ctx,
            vec![key_press(egui::Key::Escape)],
            (1280.0, 800.0),
            &mut state,
            &input,
        );
        assert_eq!(out_close, vec!["wall.settings close"]);
    }

    #[test]
    fn simulated_clicks_pick_sections_reset_dialled_knobs_and_dock_panel() {
        let ctx = egui::Context::default();
        let mut state = SettingsState::default();
        let mut input = open_input();
        input.placement.side = PanelSide::Left;
        input.dock_rect = Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(380.0, 900.0),
        ));
        input.dialled.insert("closeHoldMs".to_string());

        // Two warm-up frames so layout positions are settled.
        run_frame(&ctx, Vec::new(), (1280.0, 900.0), &mut state, &input);
        run_frame(&ctx, Vec::new(), (1280.0, 900.0), &mut state, &input);

        // Two-frame primary click (egui registers clicks on press in frame N, release in frame N+1).
        let click_at =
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
                let (mut release_out, _) = run_frame(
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
                out.append(&mut release_out);
                out
            };

        let close_out = click_at(&ctx, egui::pos2(365.0, 14.0), &mut state, &input);
        assert_eq!(close_out, vec!["wall.settings close"]);

        let right_out = click_at(&ctx, egui::pos2(345.0, 14.0), &mut state, &input);
        assert_eq!(right_out, vec!["wall.settings right"]);

        // At this width the sections are chips above the settings: click `Canvas & grid`.
        let full = crate::wall::ui::headless_pass(
            &ctx,
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 900.0),
                )),
                ..Default::default()
            },
            |root_ui| {
                let mut unused = Vec::new();
                show(root_ui.ctx(), &mut state, &input, &mut unused);
            },
        );
        fn find_text_center(
            shapes: &[egui::epaint::ClippedShape],
            needle: &str,
        ) -> Option<egui::Pos2> {
            fn walk(shape: &egui::epaint::Shape, needle: &str) -> Option<egui::Pos2> {
                match shape {
                    egui::epaint::Shape::Text(t) if t.galley.text() == needle => {
                        Some(t.pos + t.galley.size() * 0.5)
                    }
                    egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| walk(s, needle)),
                    _ => None,
                }
            }
            shapes.iter().find_map(|cs| walk(&cs.shape, needle))
        }
        let sec_pt = find_text_center(&full.shapes, "Canvas & grid")
            .expect("the Canvas & grid chip must be painted");
        assert_eq!(state.section_rects["canvas"].center(), sec_pt);
        let pick_out = click_at(&ctx, sec_pt, &mut state, &input);
        assert_eq!(pick_out, vec!["wall.settings section canvas"]);
        // It is shown on the next pass, before the wall has stored the choice.
        run_frame(&ctx, Vec::new(), (1280.0, 900.0), &mut state, &input);
        assert_eq!(state.shown_section.as_deref(), Some("canvas"));

        // Focus `closeHoldMs` via Enter, type an invalid value `-5`, press Enter: emits verb and records refusal.
        state.query = "closeHoldMs".to_string();
        state.active = 0;
        run_frame(
            &ctx,
            vec![key_press(egui::Key::Enter)],
            (1280.0, 900.0),
            &mut state,
            &input,
        );
        let (bad_out, _) = run_frame(
            &ctx,
            vec![
                egui::Event::Text("-5".to_string()),
                key_press(egui::Key::Enter),
            ],
            (1280.0, 900.0),
            &mut state,
            &input,
        );
        assert_eq!(bad_out, vec!["wall.config closeHoldMs -5"]);
        assert!(
            state
                .refused
                .get("closeHoldMs")
                .is_some_and(|m| m.contains("closeHoldMs takes a number ≥ 0")),
            "expected refusal for closeHoldMs, got {:?}",
            state.refused
        );
    }
}
