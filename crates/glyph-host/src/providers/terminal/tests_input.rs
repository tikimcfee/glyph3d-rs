//! Unit tests for pointer selection, TUI mouse tracking, macOS legacy key rules, and
//! scrollback selection synchronization.

use std::sync::Arc;
use std::time::{Duration, Instant};

use glyph_port::{Modifiers, MouseButton, SurfaceInput};
use glyph_wm::SurfaceId;
use term_cells::{rgb, MouseTracking, Screen};
use term_session::{KeyAction, MouseAction, OptionAsAlt, Role, Target, TerminalSelection};

use super::screen_util::write_screen_line;
use super::selection::sync_selection_after_screen_poll;
use super::*;
use crate::live_config::TerminalConfig;

pub(super) fn mock_terminal(
    lines: &[&str],
    modes: term_cells::Modes,
    focused: bool,
) -> TerminalProvider {
    let mut screen = Screen::new(32, 6);
    for (r, line) in lines.iter().enumerate() {
        write_screen_line(&mut screen, r as u16, line, rgb(0xff, 0xff, 0xff));
    }
    let mut term = TerminalProvider::waiting(
        SurfaceId(99),
        Target::namespace("test"),
        "mock-term".into(),
        None,
        "mock",
        (10.0, 20.0),
    );
    term.cached_screen = Arc::new(screen);
    term.backend = TerminalBackend::Mock {
        handle: 7,
        role: Role::Own,
        reconnecting: false,
        modes,
        sent: Vec::new(),
        pending_refusal: false,
        pending_screens: std::collections::VecDeque::new(),
    };
    term.last_visible_sent = Some(true);
    term.last_pace_hz_sent = Some(term_session::DEFAULT_PACE_HZ);
    term.focused = focused;
    term
}

pub(super) fn take_mock_sent(term: &mut TerminalProvider) -> Vec<MockSent> {
    match &mut term.backend {
        TerminalBackend::Mock { sent, .. } => std::mem::take(sent),
        _ => panic!("expected mock backend"),
    }
}

#[test]
fn drag_slop_multi_click_shift_extend_block_and_copy_clear() {
    let mut term = mock_terminal(
        &["hello world foo", "alpha beta  bar", "gamma delta baz"],
        term_cells::Modes::default(),
        true,
    );
    term.set_config(TerminalConfig {
        copy_on_select: true,
        ..TerminalConfig::default()
    });
    let t0 = Instant::now();

    // 1. Movement below DRAG_SLOP_PX (3px < 4px) does not start a selection.
    term.handle_input_at(
        SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: true,
            x: 2.0,
            y: 5.0,
            mods: Modifiers::default(),
        },
        t0,
        false,
    );
    term.handle_input_at(
        SurfaceInput::PointerMotion {
            x: 5.0,
            y: 5.0,
            mods: Modifiers::default(),
        },
        t0,
        false,
    );
    term.handle_input_at(
        SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: false,
            x: 5.0,
            y: 5.0,
            mods: Modifiers::default(),
        },
        t0,
        false,
    );
    assert!(!term.has_selection());
    assert_eq!(term.take_copy_on_select(), None);

    // 2. Drag >= DRAG_SLOP_PX selects cell range, copy_on_select emits on release,
    //    and copy_and_clear_selection copies & clears automatically.
    let t1 = t0 + Duration::from_secs(1);
    term.handle_input_at(
        SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: true,
            x: 1.0,
            y: 5.0,
            mods: Modifiers::default(),
        },
        t1,
        false,
    );
    term.handle_input_at(
        SurfaceInput::PointerMotion {
            x: 52.0,
            y: 5.0,
            mods: Modifiers::default(),
        },
        t1,
        false,
    );
    term.handle_input_at(
        SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: false,
            x: 52.0,
            y: 5.0,
            mods: Modifiers::default(),
        },
        t1,
        false,
    );
    assert!(term.take_selection_dirty());
    assert_eq!(term.take_copy_on_select().as_deref(), Some("hello"));
    assert_eq!(term.copy_and_clear_selection().as_deref(), Some("hello"));
    assert!(!term.has_selection());
    assert!(term.take_selection_dirty());
    // Passive hover motion (no active drag) must not dirty selection or request a redraw.
    term.handle_input_at(
        SurfaceInput::PointerMotion {
            x: 80.0,
            y: 25.0,
            mods: Modifiers::default(),
        },
        t1,
        false,
    );
    assert!(!term.take_selection_dirty());

    // 3. Multi-click cycle: 1=arm, 2=word, 3=line, 4=cell (clears & arms).
    let t2 = t1 + Duration::from_secs(1);
    for (step, dt_ms) in [(1, 0), (2, 80), (3, 160), (4, 240)] {
        let at = t2 + Duration::from_millis(dt_ms);
        term.handle_input_at(
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x: 65.0,
                y: 10.0,
                mods: Modifiers::default(),
            },
            at,
            false,
        );
        term.handle_input_at(
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: false,
                x: 65.0,
                y: 10.0,
                mods: Modifiers::default(),
            },
            at,
            false,
        );
        match step {
            1 => assert!(!term.has_selection()),
            2 => assert_eq!(term.take_copy_on_select().as_deref(), Some("world")),
            3 => assert_eq!(
                term.take_copy_on_select().as_deref(),
                Some("hello world foo")
            ),
            4 => assert!(!term.has_selection(), "4th click wraps back to cell mode"),
            _ => unreachable!(),
        }
    }

    // 4. Shift+Click extends an existing selection.
    let t3 = t2 + Duration::from_secs(1);
    // Double-click "hello" at col 2, row 0.
    for dt_ms in [0, 50] {
        let at = t3 + Duration::from_millis(dt_ms);
        term.handle_input_at(
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x: 22.0,
                y: 10.0,
                mods: Modifiers::default(),
            },
            at,
            false,
        );
        term.handle_input_at(
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: false,
                x: 22.0,
                y: 10.0,
                mods: Modifiers::default(),
            },
            at,
            false,
        );
    }
    assert_eq!(term.take_copy_on_select().as_deref(), Some("hello"));
    let shift = Modifiers {
        shift: true,
        ..Modifiers::default()
    };
    term.handle_input_at(
        SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: true,
            x: 85.0,
            y: 10.0,
            mods: shift,
        },
        t3 + Duration::from_millis(120),
        false,
    );
    term.handle_input_at(
        SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: false,
            x: 85.0,
            y: 10.0,
            mods: shift,
        },
        t3 + Duration::from_millis(130),
        false,
    );
    assert_eq!(term.take_copy_on_select().as_deref(), Some("hello world"));

    // 5. Super+Alt+Drag performs rectangular block selection.
    let block_mods = Modifiers {
        alt: true,
        super_key: true,
        ..Modifiers::default()
    };
    let t4 = t3 + Duration::from_secs(1);
    term.handle_input_at(
        SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: true,
            x: 60.0,
            y: 5.0,
            mods: block_mods,
        },
        t4,
        false,
    );
    term.handle_input_at(
        SurfaceInput::PointerMotion {
            x: 100.0,
            y: 45.0,
            mods: block_mods,
        },
        t4,
        false,
    );
    term.handle_input_at(
        SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: false,
            x: 100.0,
            y: 45.0,
            mods: block_mods,
        },
        t4,
        false,
    );
    assert!(term.selection_bounds().expect("block bounds").block);
    assert_eq!(
        term.copy_and_clear_selection().as_deref(),
        Some("worl\nbeta\ndelt")
    );

    // 6. Middle-click requests PRIMARY paste.
    term.handle_input_at(
        SurfaceInput::PointerButton {
            button: MouseButton::Middle,
            pressed: true,
            x: 10.0,
            y: 10.0,
            mods: Modifiers::default(),
        },
        t4,
        false,
    );
    assert!(term.take_middle_paste_request());
    assert!(!term.take_middle_paste_request());
}

#[test]
fn tui_mouse_tracking_suppresses_unfocused_dedups_motion_and_allows_shift_bypass() {
    let tui_modes = term_cells::Modes {
        mouse: MouseTracking::Button,
        ..term_cells::Modes::default()
    };
    let mut term = mock_terminal(&["vim buffer text"], tui_modes, false);
    let t0 = Instant::now();

    // While unfocused, TUI click + drag + release is suppressed (zero Mouse events sent).
    term.handle_input_at(
        SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: true,
            x: 12.0,
            y: 5.0,
            mods: Modifiers::default(),
        },
        t0,
        false,
    );
    term.handle_input_at(
        SurfaceInput::PointerMotion {
            x: 42.0,
            y: 5.0,
            mods: Modifiers::default(),
        },
        t0,
        false,
    );
    term.handle_input_at(
        SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: false,
            x: 42.0,
            y: 5.0,
            mods: Modifiers::default(),
        },
        t0,
        false,
    );
    assert!(
        take_mock_sent(&mut term).is_empty(),
        "click-to-focus on MouseTracking TUI must not send mouse events"
    );

    // Once focused, pointer events forward with mods and deduplicate moves within the same cell.
    term.focused = true;
    assert!(!term.wants_text_cursor(Modifiers::default()));
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::default()
    };
    term.handle_input_at(
        SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: true,
            x: 11.0,
            y: 5.0,
            mods: ctrl,
        },
        t0,
        false,
    );
    // Same cell (col 1, row 0) -> deduplicated.
    term.handle_input_at(
        SurfaceInput::PointerMotion {
            x: 18.0,
            y: 8.0,
            mods: ctrl,
        },
        t0,
        false,
    );
    // Moves to cell (col 2, row 0) -> emitted once.
    term.handle_input_at(
        SurfaceInput::PointerMotion {
            x: 24.0,
            y: 8.0,
            mods: ctrl,
        },
        t0,
        false,
    );
    term.handle_input_at(
        SurfaceInput::PointerMotion {
            x: 28.0,
            y: 8.0,
            mods: ctrl,
        },
        t0,
        false,
    );
    term.handle_input_at(
        SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: false,
            x: 28.0,
            y: 8.0,
            mods: ctrl,
        },
        t0,
        false,
    );
    let sent = take_mock_sent(&mut term);
    assert_eq!(
        sent.len(),
        3,
        "expected press + 1 deduped move + release: {sent:?}"
    );
    assert!(matches!(
        &sent[0],
        MockSent::Mouse(m) if m.action == MouseAction::Press && m.col == 1.0 && m.mods == ["Control"]
    ));
    assert!(matches!(
        &sent[1],
        MockSent::Mouse(m) if m.action == MouseAction::Move && m.col == 2.0 && m.mods == ["Control"]
    ));
    assert!(matches!(
        &sent[2],
        MockSent::Mouse(m) if m.action == MouseAction::Release && m.col == 2.0
    ));

    // Holding Shift switches cursor to text I-beam and bypasses TUI mouse tracking even if
    // Shift is released mid-drag before mouse-up.
    let shift = Modifiers {
        shift: true,
        ..Modifiers::default()
    };
    assert!(term.wants_text_cursor(shift));
    let t1 = t0 + Duration::from_secs(1);
    term.handle_input_at(
        SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: true,
            x: 1.0,
            y: 5.0,
            mods: shift,
        },
        t1,
        false,
    );
    // Shift released mid-drag: still selects host text and never leaks to TUI.
    term.handle_input_at(
        SurfaceInput::PointerMotion {
            x: 32.0,
            y: 5.0,
            mods: Modifiers::default(),
        },
        t1,
        false,
    );
    term.handle_input_at(
        SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: false,
            x: 32.0,
            y: 5.0,
            mods: Modifiers::default(),
        },
        t1,
        false,
    );
    assert!(take_mock_sent(&mut term).is_empty());
    assert_eq!(term.copy_and_clear_selection().as_deref(), Some("vim"));
}

#[test]
fn typing_clears_selection_while_modifiers_preserve_it_and_repeat_option_as_alt_flow() {
    let mut term = mock_terminal(&["hello world"], term_cells::Modes::default(), true);
    term.selection
        .selection
        .set(&term.cached_screen, 0, 0, 5, 0, false);
    assert!(term.has_selection());

    // Modifier-only key press does NOT clear selection.
    term.handle_input_at(
        SurfaceInput::Key {
            key: "Meta".into(),
            code: Some("MetaLeft".into()),
            text: None,
            pressed: true,
            repeat: false,
            mods: Modifiers {
                super_key: true,
                ..Modifiers::default()
            },
        },
        Instant::now(),
        false,
    );
    assert!(term.has_selection());

    // Repeat + explicit active_option_as_alt flow into wire Key, and typing clears selection.
    term.set_active_option_as_alt(OptionAsAlt::True);
    term.handle_input_at(
        SurfaceInput::Key {
            key: "a".into(),
            code: Some("KeyA".into()),
            text: Some("a".into()),
            pressed: true,
            repeat: true,
            mods: Modifiers {
                alt: true,
                ..Modifiers::default()
            },
        },
        Instant::now(),
        false,
    );
    assert!(!term.has_selection());
    let sent = take_mock_sent(&mut term);
    assert!(matches!(
        sent.last(),
        Some(MockSent::Key(k))
            if k.action == Some(KeyAction::Repeat)
                && k.option_as_alt == OptionAsAlt::True
                && k.key == "a"
    ));
}

#[test]
fn macos_legacy_key_rules_apply_only_on_macos_when_kitty_keyboard_is_off() {
    let opt = Modifiers {
        alt: true,
        ..Modifiers::default()
    };
    let cmd = Modifiers {
        super_key: true,
        ..Modifiers::default()
    };
    let cmd_opt = Modifiers {
        alt: true,
        super_key: true,
        ..Modifiers::default()
    };
    // Option+Left/Right -> ESC b / ESC f
    assert_eq!(
        macos_legacy_key_action(
            true,
            0,
            true,
            "ArrowLeft",
            Some("ArrowLeft"),
            None,
            opt,
            OptionAsAlt::True,
        ),
        MacosLegacyKeyAction::SendBytes(b"\x1bb")
    );
    assert_eq!(
        macos_legacy_key_action(
            true,
            0,
            false,
            "ArrowLeft",
            Some("ArrowLeft"),
            None,
            opt,
            OptionAsAlt::True,
        ),
        MacosLegacyKeyAction::Suppress
    );
    assert_eq!(
        macos_legacy_key_action(
            true,
            0,
            true,
            "ArrowRight",
            Some("ArrowRight"),
            None,
            opt,
            OptionAsAlt::True,
        ),
        MacosLegacyKeyAction::SendBytes(b"\x1bf")
    );
    // Cmd+Backspace -> Ctrl+U (\x15), unbound Cmd+Left/Right -> Ctrl+A/E (\x01/\x05)
    assert_eq!(
        macos_legacy_key_action(
            true,
            0,
            true,
            "Backspace",
            Some("Backspace"),
            None,
            cmd,
            OptionAsAlt::True,
        ),
        MacosLegacyKeyAction::SendBytes(b"\x15")
    );
    assert_eq!(
        macos_legacy_key_action(
            true,
            0,
            true,
            "ArrowLeft",
            Some("ArrowLeft"),
            None,
            cmd,
            OptionAsAlt::True,
        ),
        MacosLegacyKeyAction::SendBytes(b"\x01")
    );
    assert_eq!(
        macos_legacy_key_action(
            true,
            0,
            true,
            "ArrowRight",
            Some("ArrowRight"),
            None,
            cmd,
            OptionAsAlt::True,
        ),
        MacosLegacyKeyAction::SendBytes(b"\x05")
    );
    // Unbound Cmd+<char> suppressed; Cmd+Option+<char> suppressed when option_as_alt=False
    // (matching g3d-termd), forwarded when option_as_alt=True.
    assert_eq!(
        macos_legacy_key_action(
            true,
            0,
            true,
            "k",
            Some("KeyK"),
            Some("k"),
            cmd,
            OptionAsAlt::True,
        ),
        MacosLegacyKeyAction::Suppress
    );
    assert_eq!(
        macos_legacy_key_action(
            true,
            0,
            true,
            "å",
            Some("KeyA"),
            Some("å"),
            cmd_opt,
            OptionAsAlt::False,
        ),
        MacosLegacyKeyAction::Suppress
    );
    assert_eq!(
        macos_legacy_key_action(
            true,
            0,
            true,
            "b",
            Some("KeyB"),
            Some("b"),
            cmd_opt,
            OptionAsAlt::True,
        ),
        MacosLegacyKeyAction::Forward
    );
    assert_eq!(
        macos_legacy_key_action(
            true,
            0,
            true,
            "Enter",
            Some("Enter"),
            None,
            cmd,
            OptionAsAlt::True,
        ),
        MacosLegacyKeyAction::Forward
    );
    assert_eq!(
        macos_legacy_key_action(
            true,
            1,
            true,
            "ArrowLeft",
            Some("ArrowLeft"),
            None,
            opt,
            OptionAsAlt::True,
        ),
        MacosLegacyKeyAction::Forward
    );
    assert_eq!(
        macos_legacy_key_action(
            true,
            1,
            true,
            "k",
            Some("KeyK"),
            Some("k"),
            cmd,
            OptionAsAlt::True,
        ),
        MacosLegacyKeyAction::Forward
    );
    assert_eq!(
        macos_legacy_key_action(
            false,
            0,
            true,
            "ArrowLeft",
            Some("ArrowLeft"),
            None,
            opt,
            OptionAsAlt::Auto,
        ),
        MacosLegacyKeyAction::Forward
    );
    assert_eq!(
        macos_legacy_key_action(
            false,
            0,
            true,
            "k",
            Some("KeyK"),
            Some("k"),
            cmd,
            OptionAsAlt::Auto,
        ),
        MacosLegacyKeyAction::Forward
    );
}

#[test]
fn scrollback_selection_sync_handles_same_tick_and_both_split_tick_orderings() {
    let screen = Screen::new(20, 6);
    let full_scrollback_delta = term_session::ScreenFillDelta {
        resized: false,
        scrolled_top: 0,
        within_margins: false,
        rewritten_cols: vec![(0, 20); 6],
        vt_errors: 0,
        scrollback_repaint: true,
    };

    // 1. Same-tick: ViewReply + scrollback FULL arrive together -> shifts cleanly, never clears.
    let mut sel = TerminalSelection::new();
    sel.set(&screen, 2, 1, 8, 1, false);
    let (mut disp, mut pending) = (0u64, false);
    assert!(sync_selection_after_screen_poll(
        &mut sel,
        &screen,
        &mut disp,
        &mut pending,
        2,
        Some(&full_scrollback_delta),
    ));
    assert_eq!((sel.r0, sel.r1), (3, 3));
    assert_eq!((disp, pending), (2, false));

    // 2. Split-tick (ViewReply first, FULL second): tick 1 holds alignment on old screen,
    //    tick 2 shifts cleanly on scrollback_repaint without overlaps_rewritten clearing it.
    let mut sel = TerminalSelection::new();
    sel.set(&screen, 2, 1, 8, 1, false);
    let (mut disp, mut pending) = (0u64, false);
    assert!(!sync_selection_after_screen_poll(
        &mut sel,
        &screen,
        &mut disp,
        &mut pending,
        2,
        None,
    ));
    assert_eq!((sel.r0, sel.r1, disp), (1, 1, 0));
    assert!(sync_selection_after_screen_poll(
        &mut sel,
        &screen,
        &mut disp,
        &mut pending,
        2,
        Some(&full_scrollback_delta),
    ));
    assert_eq!((sel.r0, sel.r1, disp, pending), (3, 3, 2, false));

    // 3. Split-tick (FULL first, ViewReply second): tick 1 preserves selection across full
    //    repaint, tick 2 applies the deferred shift when ViewReply lands.
    let mut sel = TerminalSelection::new();
    sel.set(&screen, 2, 1, 8, 1, false);
    let (mut disp, mut pending) = (0u64, false);
    assert!(!sync_selection_after_screen_poll(
        &mut sel,
        &screen,
        &mut disp,
        &mut pending,
        0,
        Some(&full_scrollback_delta),
    ));
    assert_eq!((sel.r0, sel.r1, disp, pending), (1, 1, 0, true));
    assert!(sync_selection_after_screen_poll(
        &mut sel,
        &screen,
        &mut disp,
        &mut pending,
        2,
        None,
    ));
    assert_eq!((sel.r0, sel.r1, disp, pending), (3, 3, 2, false));

    // 4. Normal live rewrite (scrollback_repaint == false) over selected cols still clears.
    let live_rewrite = term_session::ScreenFillDelta {
        rewritten_cols: vec![(0, 0), (0, 0), (0, 0), (0, 10)],
        ..term_session::ScreenFillDelta::default()
    };
    assert!(sync_selection_after_screen_poll(
        &mut sel,
        &screen,
        &mut disp,
        &mut pending,
        2,
        Some(&live_rewrite),
    ));
    assert!(sel.is_empty());
}
