//! Keyboard navigation and raw key interception for the context menu.

use wall_core::menu::MenuItem;

use super::logic::{emit_close, emit_verb, RenameEdit};
use super::state::{
    pick_choice_option, set_active_row, ContextMenuState, HoldProgress, HoldSource,
};

pub(super) fn has_raw_key_press(input: &egui::InputState, target: egui::Key) -> bool {
    input.raw.events.iter().any(|ev| {
        matches!(
            ev,
            egui::Event::Key {
                key,
                pressed: true,
                ..
            } if *key == target
        )
    })
}

pub(super) fn take_key_press(input: &mut egui::InputState, target: egui::Key) -> bool {
    let mut matched = false;
    input.events.retain(|ev| match ev {
        egui::Event::Key {
            key, pressed: true, ..
        } if *key == target => {
            matched = true;
            false
        }
        _ => true,
    });
    matched
}

pub(super) fn handle_menu_navigation_keys(
    ctx: &egui::Context,
    state: &mut ContextMenuState,
    non_sep: &[&MenuItem],
    now_secs: f64,
    hold_secs: f64,
    out: &mut Vec<String>,
) {
    let count = non_sep.len();
    if count == 0 {
        return;
    }

    #[derive(Clone, Copy)]
    enum NavCmd {
        Escape,
        Down,
        Up,
        Home,
        End,
        Left,
        Right,
        Activate { key: egui::Key, repeat: bool },
        Tab,
    }

    let mut commands = Vec::new();
    ctx.input_mut(|i| {
        i.events.retain(|ev| {
            let egui::Event::Key {
                key,
                pressed: true,
                repeat,
                ..
            } = ev
            else {
                return true;
            };
            let nav = match key {
                egui::Key::Escape => Some(NavCmd::Escape),
                egui::Key::ArrowDown => Some(NavCmd::Down),
                egui::Key::ArrowUp => Some(NavCmd::Up),
                egui::Key::Home => Some(NavCmd::Home),
                egui::Key::End => Some(NavCmd::End),
                egui::Key::ArrowLeft => Some(NavCmd::Left),
                egui::Key::ArrowRight => Some(NavCmd::Right),
                egui::Key::Enter | egui::Key::Space => Some(NavCmd::Activate {
                    key: *key,
                    repeat: *repeat,
                }),
                egui::Key::Tab => Some(NavCmd::Tab),
                _ => None,
            };
            if let Some(cmd) = nav {
                commands.push(cmd);
                false
            } else {
                true
            }
        });
    });

    for cmd in commands {
        match cmd {
            NavCmd::Escape => {
                state.hold = None;
                emit_close(out);
            }
            NavCmd::Down => {
                let next = match state.active_row {
                    None => 0,
                    Some(cur) => (cur + 1) % count,
                };
                set_active_row(state, non_sep, next);
            }
            NavCmd::Up => {
                let prev = match state.active_row {
                    None => count - 1,
                    Some(cur) => (cur + count - 1) % count,
                };
                set_active_row(state, non_sep, prev);
            }
            NavCmd::Home => set_active_row(state, non_sep, 0),
            NavCmd::End => set_active_row(state, non_sep, count - 1),
            NavCmd::Left | NavCmd::Right => {
                if let Some(MenuItem::Choice { options, .. }) =
                    state.active_row.and_then(|idx| non_sep.get(idx)).copied()
                {
                    let opt_len = options.len();
                    if opt_len > 0 {
                        let cur = state.active_option.min(opt_len - 1);
                        state.active_option = match cmd {
                            NavCmd::Right => (cur + 1) % opt_len,
                            _ => (cur + opt_len - 1) % opt_len,
                        };
                        state.scroll_to_active_chip = true;
                    }
                }
            }
            NavCmd::Activate { key, repeat } => {
                let Some(active_idx) = state.active_row else {
                    continue;
                };
                let Some(&item) = non_sep.get(active_idx) else {
                    continue;
                };
                match item {
                    MenuItem::Hold { id, verb, .. } => {
                        if !repeat && state.hold.is_none() {
                            if hold_secs <= 0.0 {
                                emit_verb(out, verb, false);
                            } else {
                                state.hold = Some(HoldProgress {
                                    item_id: id.clone(),
                                    started_at_secs: now_secs,
                                    source: HoldSource::Key(key),
                                });
                            }
                        }
                    }
                    MenuItem::Action { verb, .. } => emit_verb(out, verb, false),
                    MenuItem::Rename { id, value, .. } => {
                        state.renaming = Some(RenameEdit {
                            item_id: id.clone(),
                            text: value.clone(),
                            request_focus: true,
                        });
                    }
                    MenuItem::Choice {
                        id, options, edit, ..
                    } => {
                        if let Some(chosen) =
                            options.get(state.active_option.min(options.len().saturating_sub(1)))
                        {
                            pick_choice_option(state, active_idx, id, chosen, edit.as_ref(), out);
                        }
                    }
                    MenuItem::Field { id, .. } => {
                        ctx.memory_mut(|m| m.request_focus(super::editors::field_id(id)));
                    }
                    MenuItem::Sep { .. } => {}
                }
            }
            NavCmd::Tab => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use wall_core::geom::Point;
    use wall_core::input::Platform;
    use wall_core::menu::{MenuTarget, TerminalPart};

    use super::super::test_support::{key_down, make_raw_input, run_frame, sample_wall_state};
    use super::super::{ContextMenuInput, ContextMenuState, OpenContextMenu};

    #[test]
    fn keyboard_navigation_runs_actions_choices_and_escape() {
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
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let mut state = ContextMenuState::default();

        // Down once highlights row 0 ("copy"), Enter dispatches wall.copy t1 + wall.menu close.
        let (_, out, _) = run_frame(
            &ctx,
            &mut state,
            &input,
            make_raw_input(
                (800.0, 600.0),
                0.0,
                vec![key_down(egui::Key::ArrowDown), key_down(egui::Key::Enter)],
            ),
        );
        assert_eq!(out, vec!["wall.copy t1", "wall.menu close"]);

        // Group tiled columns choice: stepping columns keeps the menu open (`stay = true`).
        let group_open = OpenContextMenu::from_wall(
            MenuTarget::Group {
                id: "g1".to_owned(),
            },
            Point::new(50.0, 50.0),
            &wall_state,
            &wall_state.config,
            Platform::Mac,
        );
        let group_input = ContextMenuInput {
            open: Some(group_open),
            ..Default::default()
        };
        // Non-sep rows on column g1: 0=frame, 1=maximize, 2=rename…, 3=layout, ...
        let (_, out_cols, _) = run_frame(
            &ctx,
            &mut state,
            &group_input,
            make_raw_input(
                (800.0, 600.0),
                0.1,
                vec![
                    key_down(egui::Key::ArrowDown),
                    key_down(egui::Key::ArrowDown),
                    key_down(egui::Key::ArrowDown),
                    key_down(egui::Key::ArrowDown),
                    key_down(egui::Key::ArrowRight),
                    key_down(egui::Key::Enter),
                ],
            ),
        );
        assert_eq!(
            out_cols,
            vec!["wall.group.layout g1 tabs", "wall.menu close"]
        );

        // Escape closes the menu.
        let (_, out_esc, _) = run_frame(
            &ctx,
            &mut state,
            &group_input,
            make_raw_input((800.0, 600.0), 0.2, vec![key_down(egui::Key::Escape)]),
        );
        assert_eq!(out_esc, vec!["wall.menu close"]);
    }
}
