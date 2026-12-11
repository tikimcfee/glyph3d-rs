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
        let (w, h) = estimate_menu_size_dims(ctx, menu, input.menu_hint);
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
                draw_caption(ui, &menu.caption, box_size.x);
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
    // An always-open text field with focus takes the keys a field takes (arrows move its
    // caret); Enter dispatches its `submit`, Escape closes the menu.
    let fields: Vec<&MenuItem> = non_sep
        .iter()
        .copied()
        .filter(|it| matches!(it, MenuItem::Field { .. }))
        .collect();
    if !fields.is_empty() && !state.had_fields {
        if let Some(first) = fields.first() {
            ctx.memory_mut(|m| m.request_focus(editors::field_id(first.id())));
        }
    }
    state.had_fields = !fields.is_empty();
    let focused_field = fields
        .iter()
        .copied()
        .find(|it| ctx.memory(|m| m.has_focus(editors::field_id(it.id()))));
    if fields.is_empty() {
        state.fields.clear();
    }
    // Read once a frame from the raw events: egui's focus pass takes a focused field's Escape
    // before this runs. Applied after the rows draw, so this frame's last keystroke reaches
    // the form before Enter starts it.
    let mut field_submit: Option<Vec<String>> = None;
    let mut field_escape = false;
    let field_active = focused_field.is_some() || state.field_had_focus;
    let frame_nr = ctx.cumulative_frame_nr();
    if field_active && !fields.is_empty() && state.last_field_key_frame != Some(frame_nr) {
        state.last_field_key_frame = Some(frame_nr);
        let (enter, escape) = ctx.input_mut(|i| {
            let keys = (
                has_raw_key_press(i, egui::Key::Enter),
                has_raw_key_press(i, egui::Key::Escape),
            );
            let _ = take_key_press(i, egui::Key::Enter);
            let _ = take_key_press(i, egui::Key::Escape);
            keys
        });
        field_escape = escape;
        if enter {
            field_submit = focused_field
                .or(fields.first().copied())
                .and_then(|it| match it {
                    MenuItem::Field { submit, .. } => Some(submit.clone()),
                    _ => None,
                });
        }
    }
    if field_active && !fields.is_empty() {
        // The menu's own arrow and Enter keys stay with the field.
    } else if state.renaming.is_some() || state.sizing.is_some() {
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

    let mut sizing_pass = false;
    let area_resp = menu_area(ctx, top_left).show(ctx, |ui| {
        if ui.is_sizing_pass() {
            sizing_pass = true;
            ui.ctx().request_discard("wall_context_menu initial sizing");
        }
        // Placed by a size not yet measured in a drawn pass: paint it at zero opacity this
        // frame (its widgets stay live; it shows next frame, placed by its drawn size, so
        // never off the screen).
        if !state.size_settled {
            ui.set_opacity(0.0);
        }
        ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
        menu_frame(ui).show(ui, |ui| {
            ui.set_min_width(MENU_MIN_WIDTH);
            ui.set_max_width(MENU_MAX_WIDTH);
            draw_caption(ui, &menu.caption, box_size.x);

            let mut row_cursor = 0usize;
            for item in &menu.items {
                match item {
                    MenuItem::Sep { .. } => draw_separator(ui),
                    MenuItem::Field {
                        id,
                        label,
                        value,
                        placeholder,
                        verb,
                        ..
                    } => {
                        row_cursor += 1;
                        editors::draw_field_row(
                            ui,
                            state,
                            id,
                            label,
                            value,
                            placeholder,
                            verb,
                            out,
                        );
                    }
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

    state.field_had_focus = fields
        .iter()
        .any(|it| ctx.memory(|m| m.has_focus(editors::field_id(it.id()))));
    if field_escape {
        emit_close(out);
    } else if let Some(submit) = field_submit {
        emit_verb(out, &submit, false);
    }

    let rect = area_resp.response.rect;
    let measured = rect.size();
    if state
        .measured_size
        .is_none_or(|prev| (prev - measured).length_sq() > 0.25)
    {
        state.measured_size = Some(measured);
        ctx.request_repaint();
    }
    if !sizing_pass && !state.size_settled {
        state.size_settled = true;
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
                    beside: [None, None],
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
                    beside: [None, None],
                },
            ],
            groups: vec![MenuGroup {
                id: "g1".to_owned(),
                name: "workers".to_owned(),
                named: true,
                layout: GroupLayout::Stack,
                columns: 2,
                bars: true,
                members: vec!["t2".to_owned()],
            }],
            agents: Vec::new(),
            clip_here: None,
            starts_agents: false,
            agent_form: None,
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
        let full = crate::ui::headless_pass(ctx, raw, |root_ui| {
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

    /// t96 cut 2 review: a long caption wraps at the menu's width and the menu, placed by a
    /// size that counts it, stays on screen near the right and bottom edges from its first
    /// frame on.
    #[test]
    fn a_long_caption_near_the_edges_keeps_the_menu_on_screen() {
        let wall_state = sample_wall_state();
        let (w, h) = (800.0, 600.0);
        for at in [
            Point::new(795.0, 300.0),
            Point::new(400.0, 595.0),
            Point::new(795.0, 595.0),
        ] {
            let mut open = OpenContextMenu::from_wall(
                MenuTarget::Terminal {
                    id: "t1".to_owned(),
                    part: TerminalPart::Body,
                },
                at,
                &wall_state,
                &wall_state.config,
                Platform::Mac,
            );
            open.caption =
                "terminal t1 · ".to_owned() + &"a long working directory name ".repeat(6);
            let input = ContextMenuInput {
                open: Some(open),
                ..Default::default()
            };
            let ctx = egui::Context::default();
            let mut state = ContextMenuState::default();
            let mut rects = Vec::new();
            for frame in 0..4 {
                let (_, _, full) = run_frame(
                    &ctx,
                    &mut state,
                    &input,
                    make_raw_input((w, h), f64::from(frame) * 0.016, vec![]),
                );
                let painted = !crate::test_support::collect_shape_texts(&full.shapes).is_empty();
                rects.push((painted, state.last_rect().expect("menu laid out")));
            }
            assert!(rects.iter().any(|(painted, _)| *painted), "the menu showed");
            // Every frame that showed the menu showed it on the screen (the first, placed by an
            // estimate, is laid out unseen).
            for (frame, (_, rect)) in rects.iter().enumerate().filter(|(_, (p, _))| *p) {
                assert!(
                    rect.min.x >= -0.5
                        && rect.min.y >= -0.5
                        && rect.max.x <= w + 0.5
                        && rect.max.y <= h + 0.5,
                    "frame {frame}, opened at {at:?}: {rect:?} runs off the {w}x{h} screen"
                );
            }
        }
    }

    /// t96 cut 2 review: a cut add-to label shows whole when its chip is hovered (the chip's
    /// response takes the hover from the label under it).
    #[test]
    fn a_cut_add_to_chip_shows_its_whole_label_on_hover() {
        use wall_core::menu::ChoiceOption;
        let wall_state = sample_wall_state();
        let mut open = OpenContextMenu::from_wall(
            MenuTarget::Terminal {
                id: "t1".to_owned(),
                part: TerminalPart::Body,
            },
            Point::new(100.0, 100.0),
            &wall_state,
            &wall_state.config,
            Platform::Mac,
        );
        let long = "WWWW WWWW WWWW WWWW WWWW";
        let short = "Ops";
        open.items.push(MenuItem::Choice {
            id: "add-to".to_owned(),
            label: "add to".to_owned(),
            detail: None,
            options: vec![
                ChoiceOption {
                    id: "long".to_owned(),
                    label: long.to_owned(),
                    verb: None,
                    on: false,
                    custom: false,
                },
                ChoiceOption {
                    id: "short".to_owned(),
                    label: short.to_owned(),
                    verb: None,
                    on: false,
                    custom: false,
                },
            ],
            edit: None,
        });
        let input = ContextMenuInput {
            open: Some(open),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        ctx.global_style_mut(|s| s.interaction.tooltip_delay = 0.0);
        let mut state = ContextMenuState::default();
        for frame in 0..3 {
            let _ = run_frame(
                &ctx,
                &mut state,
                &input,
                make_raw_input((1000.0, 800.0), f64::from(frame) * 0.016, vec![]),
            );
        }
        let count_on_hover = |state: &mut ContextMenuState, chip: &str, text: &str, t0: f64| {
            let at = state.chip_rects[chip].center();
            let mut n = 0;
            for frame in 0..3 {
                let (_, _, full) = run_frame(
                    &ctx,
                    state,
                    &input,
                    make_raw_input(
                        (1000.0, 800.0),
                        t0 + f64::from(frame) * 0.1,
                        vec![egui::Event::PointerMoved(at)],
                    ),
                );
                n = crate::test_support::collect_shape_texts(&full.shapes)
                    .iter()
                    .filter(|t| *t == text)
                    .count();
            }
            n
        };
        // The cut label (its galley keeps the whole text) and its hover: two.
        assert_eq!(count_on_hover(&mut state, "add-to.long", long, 1.0), 2);
        // A label that fits has no extra hover.
        assert_eq!(count_on_hover(&mut state, "add-to.short", short, 2.0), 1);
    }

    #[test]
    fn many_add_to_groups_wrap_inside_menu_width_without_shifting_rows_and_remain_clickable() {
        use super::logic::{CHOICE_SCROLL_MAX_H, MENU_MAX_WIDTH};
        use wall_core::menu::{MenuGroup, MenuTerminal};

        let mut wall_state = sample_wall_state();
        wall_state.terminals.push(MenuTerminal {
            id: "t-solo".to_owned(),
            name: "standalone-shell".to_owned(),
            named: true,
            cols: 100,
            rows: 30,
            hidden: false,
            group: None,
            selected: false,
            agent_view: None,
            beside: [None, None],
        });
        let group_names = [
            "alpha-lead +1",
            "beta-lead",
            "gamma-ui-lead",
            "delta-dream-lead-workspace +3",
            "epsilon-lead",
            "alpha-lead-practice",
            "zeta-builder",
            "alpha-lead-stage5c",
        ];
        wall_state.groups = group_names
            .iter()
            .enumerate()
            .map(|(i, name)| MenuGroup {
                id: format!("g-{}", i + 1),
                name: (*name).to_owned(),
                named: true,
                layout: wall_core::menu::GroupLayout::Stack,
                columns: 2,
                bars: true,
                members: vec!["t1".to_owned()],
            })
            .collect();

        let open = OpenContextMenu::from_wall(
            MenuTarget::Terminal {
                id: "t-solo".to_owned(),
                part: TerminalPart::Body,
            },
            Point::new(420.0, 120.0),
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
        let mut last_full = None;
        for frame in 0..4 {
            let (_, _, full) = run_frame(
                &ctx,
                &mut state,
                &input,
                make_raw_input((1200.0, 900.0), f64::from(frame) * 0.016, vec![]),
            );
            last_full = Some(full);
        }
        let full = last_full.expect("rendered frame");

        let menu_rect = state.last_rect().expect("menu laid out");
        assert!(
            menu_rect.width() <= MENU_MAX_WIDTH + 2.5,
            "8 add-to groups must not stretch the menu past MENU_MAX_WIDTH ({MENU_MAX_WIDTH}): rect={menu_rect:?}"
        );

        // Wrapped add-to chips use one uniform 12 px font size instead of mixed 9–12 px sizes.
        fn collect_text_font_sizes(
            shapes: &[egui::epaint::ClippedShape],
            out: &mut Vec<(String, f32)>,
        ) {
            for clipped in shapes {
                match &clipped.shape {
                    egui::Shape::Text(t) => {
                        let size = t
                            .galley
                            .job
                            .sections
                            .first()
                            .map_or(0.0, |s| s.format.font_id.size);
                        out.push((t.galley.text().to_owned(), size));
                    }
                    egui::Shape::Vec(children) => {
                        for child in children {
                            if let egui::Shape::Text(t) = child {
                                let size = t
                                    .galley
                                    .job
                                    .sections
                                    .first()
                                    .map_or(0.0, |s| s.format.font_id.size);
                                out.push((t.galley.text().to_owned(), size));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut text_sizes = Vec::new();
        collect_text_font_sizes(&full.shapes, &mut text_sizes);
        for name in &group_names {
            let found = text_sizes.iter().find(|(t, _)| t == name);
            let (_, sz) =
                found.unwrap_or_else(|| panic!("expected wrapped chip text {name:?} in shapes"));
            assert!(
                (*sz - 12.0).abs() < 0.01,
                "wrapped add-to chip {name:?} should use uniform 12 px font, got {sz}"
            );
        }

        // Every menu row above and below `add-to` stays inside `menu_rect` and shares the same left edge.
        let paste_left = state.item_rects["paste"].left();
        for (id, rect) in &state.item_rects {
            assert!(
                rect.left() >= menu_rect.left() - 0.5 && rect.right() <= menu_rect.right() + 0.5,
                "row {id} overflowed menu rect {menu_rect:?}: {rect:?}"
            );
            assert!(
                (rect.left() - paste_left).abs() <= 1.0,
                "row {id} shifted horizontally (left={}, paste left={paste_left})",
                rect.left()
            );
        }

        // Every `add-to` chip stays strictly inside `menu_rect` and wraps across multiple lines.
        let mut chip_tops = std::collections::BTreeSet::new();
        for i in 1..=group_names.len() {
            let key = format!("add-to.g-{i}");
            let crect = state
                .chip_rects
                .get(&key)
                .unwrap_or_else(|| panic!("missing chip rect {key}"));
            assert!(
                crect.left() >= menu_rect.left() && crect.right() <= menu_rect.right(),
                "chip {key} escaped menu rect {menu_rect:?}: {crect:?}"
            );
            chip_tops.insert(crect.top().round() as i32);
        }
        assert!(
            chip_tops.len() >= 2,
            "8 group chips must wrap onto multiple rows, tops={chip_tops:?}"
        );

        // Clicking both the first and last wrapped group chips runs their `wall.group.add` verb.
        for target_gid in ["g-1", "g-8"] {
            let click_pos = state.chip_rects[&format!("add-to.{target_gid}")].center();
            let (_, out, _) = run_frame(
                &ctx,
                &mut state,
                &input,
                make_raw_input(
                    (1200.0, 900.0),
                    1.0,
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
            assert_eq!(
                out,
                vec![
                    format!("wall.group.add {target_gid} t-solo"),
                    "wall.menu close".to_owned(),
                ]
            );
        }

        // With 24 groups, the wrapped chip list scrolls inside `CHOICE_SCROLL_MAX_H` so the
        // menu height stays bounded and `close` stays reachable.
        wall_state.groups = (1..=24)
            .map(|i| MenuGroup {
                id: format!("g-{i}"),
                name: format!("team-group-name-{i:02}"),
                named: true,
                layout: wall_core::menu::GroupLayout::Stack,
                columns: 2,
                bars: true,
                members: vec!["t1".to_owned()],
            })
            .collect();
        let big_open = OpenContextMenu::from_wall(
            MenuTarget::Terminal {
                id: "t-solo".to_owned(),
                part: TerminalPart::Body,
            },
            Point::new(420.0, 40.0),
            &wall_state,
            &wall_state.config,
            Platform::Mac,
        );
        let big_input = ContextMenuInput {
            open: Some(big_open),
            ..Default::default()
        };
        let mut big_state = ContextMenuState::default();
        for frame in 0..4 {
            let _ = run_frame(
                &ctx,
                &mut big_state,
                &big_input,
                make_raw_input((1200.0, 900.0), 2.0 + f64::from(frame) * 0.016, vec![]),
            );
        }
        let big_rect = big_state.last_rect().expect("big menu laid out");
        assert!(
            big_rect.width() <= MENU_MAX_WIDTH + 2.5,
            "24 groups must stay within MENU_MAX_WIDTH: {big_rect:?}"
        );
        let gap_above_split =
            big_state.item_rects["split-down"].top() - big_state.item_rects["group"].bottom();
        assert!(
            gap_above_split <= CHOICE_SCROLL_MAX_H + 56.0,
            "24-group add-to row should scroll within CHOICE_SCROLL_MAX_H ({CHOICE_SCROLL_MAX_H}), got gap={gap_above_split}"
        );
        assert!(
            big_state.item_rects["close"].bottom() <= big_rect.bottom(),
            "close row must remain inside bounded menu"
        );

        // Keyboard left/right navigation inside a scrolled 24-group chip list must scroll
        // the newly highlighted chip (`g-24`) into the visible scroll viewport.
        let scroll_bottom_limit = big_state.item_rects["split-right"].top();
        let g24_before = big_state.chip_rects["add-to.g-24"];
        assert!(
            g24_before.bottom() > scroll_bottom_limit,
            "precondition: g-24 starts below the 132 px scroll viewport (g24={g24_before:?}, limit={scroll_bottom_limit})"
        );
        // Find the `add-to` non-separator row index and activate it, then press ArrowLeft
        // to wrap from `g-1` to `g-24`.
        let add_to_idx = big_input
            .open
            .as_ref()
            .unwrap()
            .items
            .iter()
            .filter(|it| !matches!(it, MenuItem::Sep { .. }))
            .position(|it| matches!(it, MenuItem::Choice { id, .. } if id == "add-to"))
            .expect("add-to row index");
        big_state.active_row = Some(add_to_idx);
        big_state.active_option = 0;
        let _ = run_frame(
            &ctx,
            &mut big_state,
            &big_input,
            make_raw_input(
                (1200.0, 900.0),
                2.5,
                vec![
                    super::test_support::key_down(egui::Key::ArrowLeft),
                    super::test_support::key_up(egui::Key::ArrowLeft),
                ],
            ),
        );
        // Advance frames so egui's ScrollArea finishes animating `scroll_to_rect`.
        for f in 1..=30 {
            let _ = run_frame(
                &ctx,
                &mut big_state,
                &big_input,
                make_raw_input((1200.0, 900.0), 2.5 + f64::from(f) * 0.016, vec![]),
            );
        }
        assert_eq!(big_state.active_option, 23);
        let g24_after = big_state.chip_rects["add-to.g-24"];
        assert!(
            g24_after.bottom() <= scroll_bottom_limit + 2.0,
            "ArrowLeft wrapping to g-24 must scroll it into the visible viewport (before={g24_before:?}, after={g24_after:?}, limit={scroll_bottom_limit})"
        );
    }

    #[test]
    fn long_plain_and_hold_labels_stay_within_menu_max_width_and_hover_whole() {
        use super::logic::MENU_MAX_WIDTH;
        use wall_core::menu::{MenuAgent, MenuGroup, MenuTerminal};

        let long_group = "very-long-workspace-group-name-that-would-otherwise-stretch-the-menu";
        let long_agent = "very-long-worker-agent-identifier-that-would-otherwise-stretch-the-menu";
        let mut wall_state = sample_wall_state();
        wall_state.groups = vec![MenuGroup {
            id: "g-long".to_owned(),
            name: long_group.to_owned(),
            named: true,
            layout: wall_core::menu::GroupLayout::Stack,
            columns: 2,
            bars: true,
            members: vec!["t-long".to_owned()],
        }];
        wall_state.terminals.push(MenuTerminal {
            id: "t-long".to_owned(),
            name: "long-term".to_owned(),
            named: true,
            cols: 100,
            rows: 30,
            hidden: false,
            group: Some("g-long".to_owned()),
            selected: false,
            agent_view: None,
            beside: [None, None],
        });
        wall_state.agents.push(MenuAgent {
            target: long_agent.to_owned(),
            name: long_agent.to_owned(),
            attachable: true,
            on_wall: Some("t-long".to_owned()),
            status: "idle".to_owned(),
            tool: String::new(),
            offers: None,
        });

        let open = OpenContextMenu::from_wall(
            MenuTarget::Terminal {
                id: "t-long".to_owned(),
                part: TerminalPart::Body,
            },
            Point::new(100.0, 100.0),
            &wall_state,
            &wall_state.config,
            Platform::Mac,
        );
        let input = ContextMenuInput {
            open: Some(open),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        ctx.global_style_mut(|s| s.interaction.tooltip_delay = 0.0);
        let mut state = ContextMenuState::default();
        for frame in 0..4 {
            let _ = run_frame(
                &ctx,
                &mut state,
                &input,
                make_raw_input((1000.0, 800.0), f64::from(frame) * 0.016, vec![]),
            );
        }

        let menu_rect = state.last_rect().expect("menu rect");
        assert!(
            menu_rect.width() <= MENU_MAX_WIDTH + 2.5,
            "long leave/cleanup labels must not overflow MENU_MAX_WIDTH: {menu_rect:?}"
        );
        let leave_rect = state.item_rects["leave"];
        let cleanup_rect = state.item_rects["agent-cleanup"];
        assert!(leave_rect.right() <= menu_rect.right() + 0.5);
        assert!(cleanup_rect.right() <= menu_rect.right() + 0.5);

        // Hovering the elided `leave` row shows the whole label in its tooltip.
        let expected_leave = format!("take out of “{long_group}”");
        let mut hover_found = false;
        for frame in 0..3 {
            let (_, _, full) = run_frame(
                &ctx,
                &mut state,
                &input,
                make_raw_input(
                    (1000.0, 800.0),
                    1.0 + f64::from(frame) * 0.1,
                    vec![egui::Event::PointerMoved(leave_rect.center())],
                ),
            );
            if crate::test_support::collect_shape_texts(&full.shapes)
                .iter()
                .any(|t| t == &expected_leave)
            {
                hover_found = true;
            }
        }
        assert!(
            hover_found,
            "hovering elided leave row must display full label {expected_leave:?}"
        );
    }
}
