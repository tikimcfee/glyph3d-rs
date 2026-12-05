//! Port of `wall/ContextMenu.jsx` (+ `wall/holdPress.js`) onto egui 0.36,
//! backed by [`wall_core::menu`].
//!
//! Renders the wall's right-click / menu-key popup: a quiet target caption,
//! verb-backed rows (`Action`, `Hold` close with circular progress ring over
//! `close_hold_ms`, inline `Rename` field, `Choice` chips, and inline
//! `cols × rows` custom terminal size fields validated by
//! [`wall_core::menu::check_size`]), optional `"right-click again: browser menu"`
//! footer, viewport-edge flipping via [`wall_core::menu::place_menu`], and full
//! keyboard navigation (`↑`/`↓`/`Home`/`End`, `←`/`→` on choices, `Enter`/`Space`
//! including held close, `Tab` between size fields, and `Escape`).

mod editors;
mod keyboard;
mod logic;
mod rows;
mod state;

pub use logic::{
    caption_of, format_verb, ContextMenuInput, OpenContextMenu, DEFAULT_CLOSE_HOLD_MS,
};
pub use state::ContextMenuState;

use wall_core::menu::{place_menu, MenuDimensions, MenuItem};

use editors::{draw_rename_editor_row, draw_sizing_editor_row};
use keyboard::{handle_menu_navigation_keys, has_raw_key_press, take_key_press};
use logic::{
    emit_close, emit_verb, estimate_menu_size_dims, MenuInstanceKey, RenameEdit, MENU_MAX_WIDTH,
    MENU_MIN_WIDTH,
};
use rows::{
    draw_caption, draw_choice_row, draw_empty_message, draw_hold_row, draw_plain_row,
    draw_separator, menu_area, menu_frame,
};
use state::{set_active_row, HoldSource};

/// Draw the context menu into `ctx` and append any triggered wall verb lines to `out`.
///
/// Returns `true` while the menu is open so the caller routes keyboard events to
/// egui rather than to the focused terminal.
pub fn show(
    ctx: &egui::Context,
    state: &mut ContextMenuState,
    input: &ContextMenuInput,
    out: &mut Vec<String>,
) -> bool {
    let Some(menu) = &input.open else {
        if state.instance.is_some() || state.last_rect.is_some() {
            state.reset();
        }
        return false;
    };

    let key = MenuInstanceKey::of(menu);
    let current_hover = ctx.input(|i| i.pointer.hover_pos().or_else(|| i.pointer.interact_pos()));
    let just_opened = state.instance.as_ref() != Some(&key);
    if just_opened {
        *state = ContextMenuState {
            instance: Some(key),
            last_pointer_pos: current_hover,
            ..ContextMenuState::default()
        };
    }
    state.item_rects.clear();
    state.chip_rects.clear();

    let pointer_moved = match (current_hover, state.last_pointer_pos) {
        (Some(now), Some(prev)) => (now - prev).length_sq() > 0.01,
        (Some(_), None) => ctx.input(|i| i.pointer.delta().length_sq() > 0.0),
        _ => false,
    };
    if current_hover.is_some() {
        state.last_pointer_pos = current_hover;
    }

    let screen_rect = ctx.content_rect();
    let view_dims = input.viewport.unwrap_or_else(|| {
        MenuDimensions::new(
            f64::from(screen_rect.width().max(1.0)),
            f64::from(screen_rect.height().max(1.0)),
        )
    });
    let box_size = state.measured_size.unwrap_or_else(|| {
        let (w, h) = estimate_menu_size_dims(menu, input.menu_hint);
        egui::vec2(w, h)
    });
    let placed = place_menu(
        menu.at,
        MenuDimensions::new(f64::from(box_size.x), f64::from(box_size.y)),
        view_dims,
    );
    let top_left = egui::pos2(placed.x as f32, placed.y as f32);

    // Empty menu items: display a quiet empty row instead of nothing AND close cleanly.
    if menu.items.is_empty() {
        let area_resp = menu_area(ctx, top_left).show(ctx, |ui| {
            menu_frame(ui).show(ui, |ui| {
                ui.set_min_width(MENU_MIN_WIDTH);
                ui.set_max_width(MENU_MAX_WIDTH);
                draw_caption(ui, &menu.caption);
                draw_empty_message(ui, "no actions");
            });
        });
        state.last_rect = Some(area_resp.response.rect);
        state.measured_size = Some(area_resp.response.rect.size());
        if !state.closed_empty {
            state.closed_empty = true;
            emit_close(out);
        }
        return true;
    }

    let non_sep: Vec<&MenuItem> = menu.items.iter().filter(|it| !it.is_sep()).collect();
    if let Some(idx) = state.active_row {
        if idx >= non_sep.len() {
            state.active_row = Some(non_sep.len() - 1);
        }
    }
    // Drop rename/sizing state if a snapshot update removed the backing item.
    if let Some(ren) = &state.renaming {
        if !non_sep
            .iter()
            .any(|it| matches!(it, MenuItem::Rename { id, .. } if id == &ren.item_id))
        {
            state.renaming = None;
        }
    }
    if let Some(sz) = &state.sizing {
        if !non_sep
            .iter()
            .any(|it| matches!(it, MenuItem::Choice { id, edit: Some(_), .. } if id == &sz.item_id))
        {
            state.sizing = None;
        }
    }

    let now_secs = ctx.input(|i| i.time);
    let hold_secs = (input.close_hold_ms.max(0.0)) / 1000.0;

    // Intercept special keys once per frame from `raw.events` so `Focus::begin_pass`
    // consuming `Escape`/`Tab` on an already-focused `TextEdit` cannot drop them.
    let mut inline_enter = false;
    let mut inline_escape = false;
    let mut inline_tab = false;
    if state.renaming.is_some() || state.sizing.is_some() {
        let frame_nr = ctx.cumulative_frame_nr();
        if state.last_inline_key_frame != Some(frame_nr) {
            state.last_inline_key_frame = Some(frame_nr);
            ctx.input_mut(|i| {
                inline_escape = has_raw_key_press(i, egui::Key::Escape);
                inline_enter = has_raw_key_press(i, egui::Key::Enter);
                if state.sizing.is_some() {
                    inline_tab = has_raw_key_press(i, egui::Key::Tab);
                }
                let _ = take_key_press(i, egui::Key::Escape);
                let _ = take_key_press(i, egui::Key::Enter);
                if state.sizing.is_some() {
                    let _ = take_key_press(i, egui::Key::Tab);
                }
            });
        }
    } else {
        handle_menu_navigation_keys(ctx, state, &non_sep, now_secs, hold_secs, out);
    }

    // Update any keyboard-driven hold cancellation on KeyUp.
    if let Some(hold) = &state.hold {
        if let HoldSource::Key(held_key) = hold.source {
            let released = ctx.input(|i| {
                !i.key_down(held_key)
                    || i.events.iter().any(|ev| {
                        matches!(
                            ev,
                            egui::Event::Key {
                                key,
                                pressed: false,
                                ..
                            } if *key == held_key
                        )
                    })
            });
            let active_matches = state
                .active_row
                .and_then(|idx| non_sep.get(idx))
                .is_some_and(|it| matches!(it, MenuItem::Hold { id, .. } if id == &hold.item_id));
            if released || !active_matches {
                state.hold = None;
            }
        }
    }

    let area_resp = menu_area(ctx, top_left).show(ctx, |ui| {
        if ui.is_sizing_pass() {
            ui.ctx().request_discard("wall_context_menu initial sizing");
        }
        ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
        menu_frame(ui).show(ui, |ui| {
            ui.set_min_width(MENU_MIN_WIDTH);
            ui.set_max_width(MENU_MAX_WIDTH);
            draw_caption(ui, &menu.caption);

            let mut row_cursor = 0usize;
            for item in &menu.items {
                match item {
                    MenuItem::Sep { .. } => draw_separator(ui),
                    MenuItem::Action {
                        id,
                        label,
                        verb,
                        detail,
                    } => {
                        let idx = row_cursor;
                        row_cursor += 1;
                        let is_active = state.active_row == Some(idx);
                        let resp = draw_plain_row(ui, label, detail.as_deref(), None, is_active);
                        state.item_rects.insert(id.clone(), resp.rect);
                        if pointer_moved && resp.hovered() {
                            set_active_row(state, &non_sep, idx);
                        }
                        if resp.clicked() {
                            set_active_row(state, &non_sep, idx);
                            emit_verb(out, verb, false);
                        }
                    }
                    MenuItem::Rename {
                        id,
                        label,
                        verb,
                        value,
                        placeholder,
                    } => {
                        let idx = row_cursor;
                        row_cursor += 1;
                        let is_editing = state
                            .renaming
                            .as_ref()
                            .is_some_and(|ren| &ren.item_id == id);
                        if is_editing {
                            draw_rename_editor_row(
                                ui,
                                state,
                                id,
                                verb,
                                placeholder,
                                inline_enter,
                                inline_escape,
                                out,
                            );
                        } else {
                            let is_active = state.active_row == Some(idx);
                            let resp = draw_plain_row(ui, label, None, None, is_active);
                            if pointer_moved && resp.hovered() {
                                set_active_row(state, &non_sep, idx);
                            }
                            if resp.clicked() {
                                set_active_row(state, &non_sep, idx);
                                state.renaming = Some(RenameEdit {
                                    item_id: id.clone(),
                                    text: value.clone(),
                                    request_focus: true,
                                });
                            }
                        }
                    }
                    MenuItem::Choice {
                        id,
                        label,
                        detail,
                        options,
                        edit,
                    } => {
                        let idx = row_cursor;
                        row_cursor += 1;
                        let is_sizing = state.sizing.as_ref().is_some_and(|sz| &sz.item_id == id)
                            && edit.is_some();
                        if let (true, Some(size_edit)) = (is_sizing, edit.as_ref()) {
                            draw_sizing_editor_row(
                                ui,
                                state,
                                id,
                                label,
                                size_edit,
                                menu.size_error.as_deref(),
                                inline_tab,
                                inline_enter,
                                inline_escape,
                                out,
                            );
                        } else {
                            draw_choice_row(
                                ui,
                                state,
                                &non_sep,
                                idx,
                                id,
                                label,
                                detail.as_deref(),
                                options,
                                edit.as_ref(),
                                pointer_moved,
                                out,
                            );
                        }
                    }
                    MenuItem::Hold {
                        id,
                        label,
                        verb,
                        detail,
                    } => {
                        let idx = row_cursor;
                        row_cursor += 1;
                        draw_hold_row(
                            ui,
                            state,
                            &non_sep,
                            idx,
                            id,
                            label,
                            detail.as_deref(),
                            verb,
                            pointer_moved,
                            now_secs,
                            hold_secs,
                            out,
                        );
                    }
                }
            }
        });
    });

    let rect = area_resp.response.rect;
    let measured = rect.size();
    if state
        .measured_size
        .is_none_or(|prev| (prev - measured).length_sq() > 0.25)
    {
        state.measured_size = Some(measured);
        ctx.request_repaint();
    }
    state.last_rect = Some(rect);

    // Dismiss on any press outside the menu box (ignoring the opening secondary press itself).
    let clicked_outside = !just_opened
        && ctx.input(|i| {
            i.events.iter().any(|ev| {
                matches!(
                    ev,
                    egui::Event::PointerButton {
                        pos,
                        pressed: true,
                        ..
                    } if !rect.contains(*pos)
                )
            })
        });
    if clicked_outside {
        emit_close(out);
    }

    true
}

#[cfg(test)]
mod test_support {
    use wall_core::menu::{GroupLayout, MenuConfig, MenuGroup, MenuState, MenuTerminal};

    use super::{show, ContextMenuInput, ContextMenuState};

    pub(super) fn sample_wall_state() -> MenuState {
        MenuState {
            focused_id: Some("t2".to_owned()),
            selection: vec!["t2".to_owned()],
            fullscreen: None,
            sidebar_open: false,
            status_window_open: false,
            settings_panel_open: false,
            config: MenuConfig::default(),
            terminals: vec![
                MenuTerminal {
                    id: "t1".to_owned(),
                    name: "build-shell".to_owned(),
                    named: true,
                    cols: 100,
                    rows: 30,
                    hidden: false,
                    group: None,
                    selected: true,
                    agent_view: None,
                },
                MenuTerminal {
                    id: "t2".to_owned(),
                    name: "logs".to_owned(),
                    named: false,
                    cols: 80,
                    rows: 24,
                    hidden: false,
                    group: Some("g1".to_owned()),
                    selected: false,
                    agent_view: None,
                },
            ],
            groups: vec![MenuGroup {
                id: "g1".to_owned(),
                name: "workers".to_owned(),
                named: true,
                layout: GroupLayout::Tile,
                columns: 2,
                bars: true,
                members: vec!["t2".to_owned()],
            }],
            agents: Vec::new(),
            clip_here: None,
        }
    }

    pub(super) fn make_raw_input(
        size: (f32, f32),
        time: f64,
        events: Vec<egui::Event>,
    ) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(size.0, size.1),
            )),
            time: Some(time),
            events,
            ..Default::default()
        }
    }

    pub(super) fn key_down(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    pub(super) fn key_up(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    pub(super) fn run_frame(
        ctx: &egui::Context,
        state: &mut ContextMenuState,
        input: &ContextMenuInput,
        raw: egui::RawInput,
    ) -> (bool, Vec<String>, egui::FullOutput) {
        let mut out = Vec::new();
        let mut wants_keys = false;
        let full = crate::wall::ui::headless_pass(ctx, raw, |root_ui| {
            wants_keys = show(root_ui.ctx(), state, input, &mut out);
        });
        (wants_keys, out, full)
    }
}

#[cfg(test)]
mod tests {
    use wall_core::geom::Point;
    use wall_core::input::Platform;
    use wall_core::menu::{MenuItem, MenuTarget, TerminalPart};

    use super::logic::MENU_MIN_WIDTH;
    use super::test_support::{make_raw_input, run_frame, sample_wall_state};
    use super::{ContextMenuInput, ContextMenuState, OpenContextMenu};

    #[test]
    fn lays_out_across_viewport_sizes_and_flips_inside_bounds() {
        let wall_state = sample_wall_state();
        let open = OpenContextMenu::from_wall(
            MenuTarget::Terminal {
                id: "t1".to_owned(),
                part: TerminalPart::Body,
            },
            Point::new(780.0, 560.0),
            &wall_state,
            &wall_state.config,
            Platform::Mac,
        );
        let input = ContextMenuInput {
            open: Some(open),
            menu_hint: true,
            ..Default::default()
        };

        for (w, h) in [(320.0, 240.0), (800.0, 600.0), (1600.0, 1000.0)] {
            let ctx = egui::Context::default();
            let mut state = ContextMenuState::default();
            // Run two frames so measured_size settles.
            let (wants1, out1, _) = run_frame(
                &ctx,
                &mut state,
                &input,
                make_raw_input((w, h), 0.0, vec![]),
            );
            let (wants2, out2, _) = run_frame(
                &ctx,
                &mut state,
                &input,
                make_raw_input((w, h), 0.016, vec![]),
            );
            assert!(wants1 && wants2);
            assert!(out1.is_empty() && out2.is_empty());
            let rect = state.last_rect().expect("menu rect recorded");
            assert!(rect.width() >= MENU_MIN_WIDTH - 1.0);
            if w >= rect.width() + 8.0 {
                assert!(
                    rect.right() <= w - 3.0,
                    "menu right {} should stay inside viewport width {w}",
                    rect.right()
                );
            }
        }
    }

    #[test]
    fn simulated_click_on_action_row_and_empty_input_emit_expected_verbs() {
        let ctx = egui::Context::default();
        let mut state = ContextMenuState::default();

        // Empty items: draws "no actions" box (non-empty shapes) AND emits wall.menu close.
        let empty_input = ContextMenuInput {
            open: Some(OpenContextMenu {
                target: MenuTarget::Canvas { world: None },
                at: Point::new(20.0, 20.0),
                caption: "canvas".to_owned(),
                items: vec![],
                size_error: None,
            }),
            ..Default::default()
        };
        let (_, empty_out, empty_full) = run_frame(
            &ctx,
            &mut state,
            &empty_input,
            make_raw_input((640.0, 480.0), 0.0, vec![]),
        );
        assert_eq!(empty_out, vec!["wall.menu close"]);
        assert!(!empty_full.shapes.is_empty());

        // Single action row clicked by pointer.
        let one_item_input = ContextMenuInput {
            open: Some(OpenContextMenu {
                target: MenuTarget::Terminal {
                    id: "t3".to_owned(),
                    part: TerminalPart::Title,
                },
                at: Point::new(30.0, 30.0),
                caption: "t3".to_owned(),
                items: vec![MenuItem::Action {
                    id: "frame".to_owned(),
                    label: "frame".to_owned(),
                    verb: vec!["wall.reveal".to_owned(), "t3".to_owned()],
                    detail: None,
                }],
                size_error: None,
            }),
            ..Default::default()
        };
        let _ = run_frame(
            &ctx,
            &mut state,
            &one_item_input,
            make_raw_input((640.0, 480.0), 0.1, vec![]),
        );
        let box_rect = state.last_rect().expect("menu box laid out");
        let click_pos = egui::pos2(box_rect.center().x, box_rect.bottom() - 12.0);
        let (_, click_out, _) = run_frame(
            &ctx,
            &mut state,
            &one_item_input,
            make_raw_input(
                (640.0, 480.0),
                0.2,
                vec![
                    egui::Event::PointerMoved(click_pos),
                    egui::Event::PointerButton {
                        pos: click_pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                    egui::Event::PointerButton {
                        pos: click_pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            ),
        );
        assert_eq!(click_out, vec!["wall.reveal t3", "wall.menu close"]);
    }
}
