//! Unit tests for `session` state cursors, wire/cell modes, clear-hold scanning, fill-delta
//! merging, double-buffered screen sync, and session-thread panic guards.

mod async_io;

use super::run_session_thread;
use super::screen_sync::{
    cell_modes_to_wire_modes, cells_screen_modes, clear_opens_frame, clear_screen_cells,
    daemon_repaints_after_grow, merge_wire_modes, merge_wire_modes_for_proto,
    ping_pong_sync_screen, release_clear_hold_on_safety_timeout, step_cells_clear_hold,
    sync_screen_into, wire_modes_to_cell_modes,
};
use super::types::{
    PendingFillDelta, PublishedMeta, PublishedSlot, ScreenFillDelta, ScrollbackState,
    SessionCounters, SessionFlags, SessionShared, StateCursor,
};
use crate::conn::PanelConnState;
use crate::inbox::SessionInbox;
use local_sock::sync::Locked;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use term_cells::{Modes, MouseFormat, MouseTracking, Screen};
use termd_client::{Modes as WireModes, Role};

#[test]
fn a_session_thread_that_panics_closes_its_inbox_and_says_the_terminal_is_lost() {
    let shared = dummy_shared();
    let inbox = SessionInbox::new(4096);
    let woken = std::sync::atomic::AtomicUsize::new(0);
    let wake = || {
        woken.fetch_add(1, Ordering::SeqCst);
    };
    let seen_meta_gen = shared.published.lock().unwrap().meta.meta_gen;
    // The worst place to fail: holding the slot the event loop reads.
    run_session_thread("t", &inbox, &shared, &wake, || {
        let _slot = shared.published.lock().unwrap();
        panic!("made to fail");
    });

    assert!(
        !inbox.push(termd_client::Event::Bell { handle: 1 }),
        "the router still queues for a thread that is gone"
    );
    assert!(shared.published.is_poisoned());
    let slot = shared.published.locked();
    assert!(
        matches!(&slot.meta.conn_state, PanelConnState::Lost { detail } if detail.contains("made to fail")),
        "got {:?}",
        slot.meta.conn_state
    );
    assert!(slot.meta.meta_gen > seen_meta_gen);
    assert_eq!((slot.screen.cols, slot.screen.rows), (0, 0));
    assert!(shared.has_news.load(Ordering::Acquire));
    assert_eq!(woken.load(Ordering::SeqCst), 1);
}

#[test]
fn a_session_thread_that_returns_closes_its_inbox_and_says_nothing() {
    let shared = dummy_shared();
    let inbox = SessionInbox::new(4096);
    let seen_meta_gen = shared.published.lock().unwrap().meta.meta_gen;
    run_session_thread("t", &inbox, &shared, &|| panic!("woken"), || {});
    assert!(!inbox.push(termd_client::Event::Bell { handle: 1 }));
    assert_eq!(shared.published.locked().meta.meta_gen, seen_meta_gen);
    assert!(!shared.has_news.load(Ordering::Acquire));
}

#[test]
fn state_cursor_accepts_non_dense_monotonic_ver_and_new_instance_and_rejects_stale() {
    let cur = StateCursor {
        instance: "inst-a".into(),
        generation: 2,
        ver: 5,
    };
    assert!(!cur.accepts("inst-a", 2, 4));
    assert!(!cur.accepts("inst-a", 2, 5));
    assert!(!cur.accepts("inst-a", 1, 999));
    // Non-dense gap accepted cleanly.
    assert!(cur.accepts("inst-a", 2, 9));
    // Higher generation resets ver ordering cleanly.
    assert!(cur.accepts("inst-a", 3, 1));
    // New instance resets both generation and ver.
    assert!(cur.accepts("inst-b", 1, 1));
}

#[test]
fn a_clear_outside_a_sync_frame_holds_until_the_next_frame_ends() {
    let (mut uses, mut awaiting) = (false, false);
    clear_opens_frame(b"\x1b[?2026hhi\x1b[?2026l", false, &mut uses, &mut awaiting);
    assert!(uses && !awaiting);
    clear_opens_frame(b"\x1b[2J\x1b[3J", false, &mut uses, &mut awaiting);
    assert!(awaiting);
    clear_opens_frame(b"\x1b[?2026h\x1b[Jrow one", false, &mut uses, &mut awaiting);
    assert!(awaiting);
    clear_opens_frame(b"row two\x1b[?2026l", true, &mut uses, &mut awaiting);
    assert!(!awaiting);
    clear_opens_frame(b"\x1b[2Jrepaint", true, &mut uses, &mut awaiting);
    assert!(!awaiting);
    clear_opens_frame(
        b"\x1b[2J\x1b[?2026hall\x1b[?2026l",
        false,
        &mut uses,
        &mut awaiting,
    );
    assert!(!awaiting);
    let (mut plain_uses, mut plain_awaiting) = (false, false);
    clear_opens_frame(b"\x1b[2J", false, &mut plain_uses, &mut plain_awaiting);
    assert!(!plain_uses && !plain_awaiting);
}

#[test]
fn safety_timeout_drops_uses_sync_only_when_no_frame_is_open() {
    let (mut uses, mut awaiting) = (true, true);
    release_clear_hold_on_safety_timeout(false, &mut uses, &mut awaiting);
    assert!(!awaiting);
    assert!(!uses);

    let (mut uses, mut awaiting) = (true, true);
    release_clear_hold_on_safety_timeout(true, &mut uses, &mut awaiting);
    assert!(!awaiting);
    assert!(uses);
}

pub(super) fn dummy_shared() -> Arc<SessionShared> {
    Arc::new(SessionShared {
        published: Mutex::new(PublishedSlot {
            screen: Screen::new(80, 24),
            meta: PublishedMeta {
                state_cursor: None,
                state_event: None,
                created_at: None,
                osc_title: String::new(),
                pwd: None,
                modes: Modes::default(),
                mouse_sgr: false,
                cursor_color: 0,
                scrollback: ScrollbackState::default(),
                bell_total: 0,
                role: Role::Own,
                owner: None,
                last_writer: None,
                transient_own: false,
                cached_lease: None,
                was_durable_owner: false,
                suspended: false,
                conn_state: PanelConnState::default(),
                exit: None,
                closed: false,
                last_error: None,
                meta_gen: 0,
            },
            pending_delta: PendingFillDelta::default(),
            pending_notices: Vec::new(),
            pending_take_refusals: Vec::new(),
            pending_clipboard_writes: VecDeque::new(),
        }),
        has_news: AtomicBool::new(false),
        counters: SessionCounters::new(60),
        flags: SessionFlags::new(true),
    })
}

fn wire(mouse: bool, sgr: bool) -> WireModes {
    WireModes {
        alt: true,
        mouse,
        mouse_sgr: sgr,
        bracketed_paste: true,
        app_cursor: false,
        focus: true,
        mouse_tracking: None,
        mouse_format: None,
        kitty_keyboard: None,
    }
}

#[test]
fn protocol_1_11_modes_name_the_exact_mouse_level_format_and_kitty_flags() {
    let base = Modes {
        mouse: MouseTracking::Normal,
        mouse_format: MouseFormat::Urxvt,
        kitty_keyboard: 3,
        ..Modes::default()
    };
    let exact = WireModes {
        mouse_tracking: Some(termd_client::MouseTracking::Any),
        mouse_format: Some(termd_client::MouseFormat::SgrPixels),
        kitty_keyboard: Some(9),
        ..wire(true, false)
    };
    let m = merge_wire_modes(base, exact);
    assert_eq!(m.mouse, MouseTracking::Any);
    assert_eq!(m.mouse_format, MouseFormat::SgrPixels);
    assert_eq!(m.kitty_keyboard, 9);
    assert!(m.alt_screen && m.bracketed_paste && m.focus_events && !m.app_cursor);
    // 1.11 with tracking but no format: the classic encoding (or SGR by the coarse flag).
    let x10 = WireModes {
        mouse_tracking: Some(termd_client::MouseTracking::Button),
        ..wire(true, false)
    };
    assert_eq!(merge_wire_modes(base, x10).mouse_format, MouseFormat::X10);
    assert_eq!(merge_wire_modes(base, x10).mouse, MouseTracking::Button);
    let sgr = WireModes {
        mouse_tracking: Some(termd_client::MouseTracking::Button),
        ..wire(true, true)
    };
    assert_eq!(merge_wire_modes(base, sgr).mouse_format, MouseFormat::Sgr);
    assert_eq!(wire_modes_to_cell_modes(exact).mouse, MouseTracking::Any);
    assert_eq!(wire_modes_to_cell_modes(exact).kitty_keyboard, 9);
    assert_eq!(
        wire_modes_to_cell_modes(exact).mouse_format,
        MouseFormat::SgrPixels
    );
}

#[test]
fn protocol_1_10_modes_keep_the_locally_parsed_specifics() {
    let base = Modes {
        mouse: MouseTracking::Button,
        mouse_format: MouseFormat::Urxvt,
        kitty_keyboard: 3,
        synchronized_output: true,
        ..Modes::default()
    };
    let m = merge_wire_modes(base, wire(true, false));
    assert_eq!(m.mouse, MouseTracking::Button);
    assert_eq!(m.mouse_format, MouseFormat::Urxvt);
    assert_eq!(m.kitty_keyboard, 3);
    assert!(m.synchronized_output);
    let off = merge_wire_modes(base, wire(false, false));
    assert_eq!(off.mouse, MouseTracking::Off);
    assert_eq!(off.mouse_format, MouseFormat::X10);
    assert_eq!(
        wire_modes_to_cell_modes(wire(true, false)).mouse,
        MouseTracking::Normal
    );
    assert_eq!(
        wire_modes_to_cell_modes(wire(true, false)).kitty_keyboard,
        0
    );
    // 1.11 authoritative merge clears kitty_keyboard when None, while 1.10 keeps local 3.
    let cleared_1_11 = merge_wire_modes_for_proto(base, wire(false, false), true);
    assert_eq!(cleared_1_11.kitty_keyboard, 0);
    assert!(cleared_1_11.synchronized_output);
    let kept_1_10 = merge_wire_modes_for_proto(base, wire(false, false), false);
    assert_eq!(kept_1_10.kitty_keyboard, 3);
}

#[test]
fn cells_clear_hold_releases_immediately_on_single_burst_redraw() {
    let mut uses_sync = false;
    let mut clear_hold = false;
    // 1. TUI previously used SYNC_ACTIVE, latching `uses_sync`.
    step_cells_clear_hold(
        false,
        true,
        false,
        true,
        true,
        &mut uses_sync,
        &mut clear_hold,
    );
    assert!(uses_sync && !clear_hold);
    step_cells_clear_hold(
        true,
        false,
        false,
        true,
        true,
        &mut uses_sync,
        &mut clear_hold,
    );
    assert!(uses_sync && !clear_hold);
    // 2. Burst 1: `\x1b[2J` empties the screen outside SYNC_ACTIVE -> hold opens.
    step_cells_clear_hold(
        false,
        false,
        false,
        true,
        false,
        &mut uses_sync,
        &mut clear_hold,
    );
    assert!(clear_hold);
    // 3. Burst 2: single-burst `\x1b[?2026h<redraw>\x1b[?2026l` arrives with SYNC_ACTIVE = 0
    //    and visible text -> hold MUST release immediately (not stall for 1s safety timeout).
    step_cells_clear_hold(
        false,
        false,
        false,
        false,
        true,
        &mut uses_sync,
        &mut clear_hold,
    );
    assert!(!clear_hold);
    assert!(uses_sync, "sync capability must remain latched");
}

#[test]
fn cell_modes_round_trip_through_1_11_wire_modes_and_cells_screen_modes() {
    for mouse in [
        MouseTracking::Off,
        MouseTracking::X10,
        MouseTracking::Normal,
        MouseTracking::Button,
        MouseTracking::Any,
    ] {
        for mouse_format in [
            MouseFormat::X10,
            MouseFormat::Utf8,
            MouseFormat::Sgr,
            MouseFormat::Urxvt,
            MouseFormat::SgrPixels,
        ] {
            let m = Modes {
                alt_screen: true,
                mouse,
                mouse_format: if mouse == MouseTracking::Off {
                    MouseFormat::X10
                } else {
                    mouse_format
                },
                bracketed_paste: true,
                app_cursor: true,
                focus_events: false,
                kitty_keyboard: 5,
                synchronized_output: false,
            };
            let w = cell_modes_to_wire_modes(m, false);
            assert_eq!(wire_modes_to_cell_modes(w), m, "{m:?} via {w:?}");
            let synced = cells_screen_modes(Some(w), true);
            assert_eq!(
                synced,
                Modes {
                    synchronized_output: true,
                    ..m
                }
            );
        }
    }
    // 1.10-shaped JSON (no 1.11 fields) still decodes, and default 1.11 modes stay 1.10 JSON.
    let json = serde_json::to_value(cell_modes_to_wire_modes(Modes::default(), false)).unwrap();
    assert!(json.get("mouse_tracking").is_none() && json.get("kitty_keyboard").is_none());
    assert_eq!(cells_screen_modes(None, false), Modes::default());
}

#[test]
fn a_daemon_repaints_after_a_grow_from_protocol_1_6_on() {
    for (proto, repaints) in [
        ([1, 0], false),
        ([1, 5], false),
        ([1, 6], true),
        ([1, 10], true),
        ([2, 0], true),
    ] {
        assert_eq!(daemon_repaints_after_grow(proto), repaints);
    }
}

fn delta(
    resized: bool,
    scrolled_top: u32,
    within_margins: bool,
    rewritten_cols: Vec<(u16, u16)>,
) -> ScreenFillDelta {
    ScreenFillDelta {
        resized,
        scrolled_top,
        within_margins,
        rewritten_cols,
        vt_errors: 0,
        scrollback_repaint: false,
    }
}

#[test]
fn fill_delta_accumulates_scrolls_shifts_prior_rewrites_and_unions_spans() {
    let mut acc = PendingFillDelta::default();
    assert_eq!(acc.take(), None);
    acc.merge(
        &delta(
            false,
            0,
            false,
            vec![(0, 0), (0, 0), (0, 0), (0, 0), (2, 6)],
        ),
        20,
        6,
    );
    acc.merge(
        &delta(
            false,
            2,
            false,
            vec![(0, 0), (0, 0), (8, 12), (0, 0), (0, 0), (0, 4)],
        ),
        20,
        6,
    );
    acc.merge(&delta(false, 1, false, Vec::new()), 20, 6);
    let merged = acc.take().expect("accumulated delta");
    assert!(!merged.resized);
    assert_eq!(merged.scrolled_top, 3);
    assert!(!merged.within_margins);
    assert_eq!(
        merged.rewritten_cols,
        vec![(0, 0), (2, 12), (0, 0), (0, 0), (0, 4)]
    );
}

#[test]
fn fill_delta_preserves_margin_scroll_and_ors_resize_and_avoids_empty_alloc() {
    let mut pure = PendingFillDelta::default();
    pure.merge(&delta(false, 2, false, Vec::new()), 20, 6);
    pure.merge(&delta(false, 3, false, Vec::new()), 20, 6);
    let d = pure.take().expect("pure scroll");
    assert_eq!(d.scrolled_top, 5);
    assert_eq!(d.rewritten_cols.capacity(), 0);

    let mut resized = PendingFillDelta::default();
    let mut d1 = delta(false, 1, false, vec![(1, 5)]);
    d1.vt_errors = 2;
    let mut d2 = delta(true, 0, false, Vec::new());
    d2.vt_errors = 3;
    resized.merge(&d1, 20, 4);
    resized.merge(&d2, 30, 8);
    let d = resized.take().expect("resized");
    assert!(d.resized);
    assert_eq!(d.vt_errors, 5);
}

#[test]
fn sync_screen_into_copies_osc8_links_and_cursor_color_and_bumps_generation() {
    let mut src = Screen::new(20, 4);
    let mut dst = Screen::new(20, 4);
    let _ = sync_screen_into(&src, "", &mut dst);
    let g0 = dst.generation;
    assert!(!sync_screen_into(&src, "", &mut dst));

    src.hyperlinks.push("https://example.org/osc8".to_owned());
    src.link_spans.push(term_cells::LinkSpan {
        row: 0,
        start_col: 2,
        end_col: 10,
        link_id: 0,
    });
    assert!(sync_screen_into(&src, "", &mut dst));
    assert!(dst.generation > g0);
    assert_eq!(dst.hyperlink_at(5, 0), Some("https://example.org/osc8"));

    // Style table changes (push or in-place re-resolve via styles_gen) sync across
    // `sync_screen_into` and `clear_screen_cells` truncates styles to 1 and bumps `styles_gen`.
    let g1 = dst.generation;
    let s1 = src.push_resolved_style(term_cells::rgb(1, 2, 3), term_cells::rgb(4, 5, 6), 0, 0);
    assert_eq!(s1, 1);
    assert!(sync_screen_into(&src, "", &mut dst));
    assert!(dst.generation > g1);
    assert_eq!(dst.styles_gen, src.styles_gen);
    assert_eq!(dst.styles, src.styles);
    assert!(!sync_screen_into(&src, "", &mut dst));

    // In-place re-resolution (same length, higher styles_gen) also propagates.
    src.styles[1].fg = term_cells::rgb(9, 8, 7);
    src.styles_gen = src.styles_gen.wrapping_add(1);
    assert!(sync_screen_into(&src, "", &mut dst));
    assert_eq!(dst.styles_gen, src.styles_gen);
    assert_eq!(dst.styles[1].fg, term_cells::rgb(9, 8, 7));

    // `clear_screen_cells` truncates styles to 1 and bumps `styles_gen`.
    let cleared_gen_before = src.styles_gen;
    clear_screen_cells(&mut src);
    assert_eq!(src.styles.len(), 1);
    assert!(src.styles_gen > cleared_gen_before);
    assert!(sync_screen_into(&src, "", &mut dst));
    assert_eq!(dst.styles.len(), 1);
    assert_eq!(dst.styles_gen, src.styles_gen);
}

#[test]
fn sync_screen_into_keeps_generation_in_lockstep_across_title_and_mode_updates() {
    let mut working = Screen::new(20, 4);
    let mut dst = Screen::new(20, 4);
    let dst_id = dst.screen_id;
    assert_ne!(working.screen_id, dst_id);

    // Seed rows 0..4 with distinct contents and sync once.
    for r in 0..4u16 {
        working.row_mut(r)[0].content = u32::from(b'A' + r as u8);
        working.touch_row(r);
    }
    assert!(sync_screen_into(&working, "", &mut dst));
    assert_eq!(
        dst.screen_id, dst_id,
        "sync_screen_into must preserve dst.screen_id"
    );
    assert_eq!(dst.generation, working.generation);
    let row_gens_before = dst.row_gen.clone();

    // Repeated title-spinner and mode-only updates bump working.generation in lockstep;
    // sync_screen_into must NOT advance dst.generation past working.generation or copy rows.
    for i in 0..5u32 {
        working.title = format!("spinner-{i}");
        working.modes.alt_screen = i % 2 == 1;
        working.generation += 1;
        assert!(sync_screen_into(&working, &working.title, &mut dst));
        assert_eq!(dst.screen_id, dst_id);
        assert_eq!(dst.generation, working.generation);
        assert_eq!(dst.title, working.title);
        assert_eq!(dst.modes, working.modes);
        assert_eq!(dst.row_gen, row_gens_before);
    }

    // Now touch only row 2: dst.row_gen[2] == dst.generation > prev_dst_gen, and rows
    // 0, 1, 3 are untouched (not spuriously recopied).
    let prev_dst_gen = dst.generation;
    // Put a sentinel directly into dst row 0 to prove untouched rows are not recopied.
    dst.row_mut(0)[1].content = '!' as u32;
    working.row_mut(2)[0].content = 'Z' as u32;
    working.touch_row(2);
    assert!(sync_screen_into(&working, &working.title, &mut dst));
    assert_eq!(dst.screen_id, dst_id);
    assert!(dst.generation > prev_dst_gen);
    assert_eq!(dst.generation, working.generation);
    assert_eq!(dst.row_gen[2], dst.generation);
    assert_eq!(dst.row(2)[0].content, 'Z' as u32);
    assert_eq!(
        dst.row_gen[0], row_gens_before[0],
        "untouched row 0 must keep its prior row_gen"
    );
    assert_eq!(
        dst.row(0)[1].content,
        '!' as u32,
        "untouched row 0 must not be recopied"
    );
    assert_eq!(dst.row_gen[1], row_gens_before[1]);
    assert_eq!(dst.row_gen[3], row_gens_before[3]);
}

#[test]
fn ping_pong_sync_screen_keeps_generation_monotonic_across_mode_flip_and_touch_row() {
    let initial = Screen::new(20, 4);
    let screen_id = initial.screen_id;
    let mut front = Arc::new(initial.clone());
    let mut back = Arc::new(initial);
    let mut published = Screen::new(20, 4);
    let g0 = published.generation;
    let mut modes = published.modes;

    // Initial row write -> gen g0 + 1.
    published.row_mut(0)[0].content = 'A' as u32;
    published.touch_row(0);
    assert!(ping_pong_sync_screen(
        &published,
        modes,
        &published.title,
        &mut front,
        &mut back
    ));
    assert_eq!(front.screen_id, screen_id);
    assert_eq!(front.generation, g0 + 1);

    // Second row write -> gen g0 + 2 (front=g0+2, back=g0+1).
    published.row_mut(1)[0].content = 'B' as u32;
    published.touch_row(1);
    assert!(ping_pong_sync_screen(
        &published,
        modes,
        &published.title,
        &mut front,
        &mut back
    ));
    assert_eq!(front.screen_id, screen_id);
    assert_eq!(front.generation, g0 + 2);
    assert_eq!(back.generation, g0 + 1);

    // A mode flips in the metadata, and the published screen is as it was (a publication
    // without a screen): the reader has the mode, and its screen did not change.
    modes.bracketed_paste = !modes.bracketed_paste;
    assert_ne!(published.modes, modes);
    assert!(!ping_pong_sync_screen(
        &published,
        modes,
        &published.title,
        &mut front,
        &mut back
    ));
    assert_eq!(front.screen_id, screen_id);
    assert_eq!(front.modes, modes);
    assert_eq!(front.generation, g0 + 2, "no mode is drawn");
    assert_eq!(front.row(1)[0].content, 'B' as u32);

    // The same for a title: in the metadata only, and the reader's screen carries it.
    assert_ne!(published.title, "a new title");
    assert!(!ping_pong_sync_screen(
        &published,
        modes,
        "a new title",
        &mut front,
        &mut back
    ));
    assert_eq!(front.title, "a new title");
    assert_eq!(front.modes, modes);
    assert_eq!(front.generation, g0 + 2, "nor a title");
    assert!(!ping_pong_sync_screen(
        &published,
        modes,
        "a new title",
        &mut front,
        &mut back
    ));
    let title = "a new title";

    // Taken again with nothing new (news that is neither screen nor metadata, say a
    // notice): the mode stays. The published screen still carries the old one, and the
    // reader does not go back to it.
    assert!(!ping_pong_sync_screen(
        &published, modes, title, &mut front, &mut back
    ));
    assert_eq!(front.modes, modes);
    assert_eq!(front.generation, g0 + 2);

    // The next row write moves the generation strictly on, so `TerminalProvider::poll`
    // never drops it.
    published.row_mut(2)[0].content = 'C' as u32;
    published.touch_row(2);
    assert!(ping_pong_sync_screen(
        &published, modes, title, &mut front, &mut back
    ));
    assert_eq!(front.screen_id, screen_id);
    assert!(front.generation > g0 + 2);
    assert_eq!(front.row(2)[0].content, 'C' as u32);
    assert_eq!(front.modes, modes);

    // And once more for the buffer that was the back one through all of this.
    let gen_before = front.generation;
    published.row_mut(3)[0].content = 'D' as u32;
    published.touch_row(3);
    assert!(ping_pong_sync_screen(
        &published, modes, title, &mut front, &mut back
    ));
    assert!(front.generation > gen_before);
    assert_eq!(
        (0..4).map(|r| front.row(r)[0].content).collect::<Vec<_>>(),
        "ABCD".chars().map(u32::from).collect::<Vec<_>>()
    );
    assert_eq!(front.modes, modes);
    assert_eq!(front.title, title);
}

fn clear_opens_frame_reference(
    bytes: &[u8],
    in_frame: bool,
    uses_sync: &mut bool,
    awaiting: &mut bool,
) -> bool {
    const BEGIN: &[u8] = b"\x1b[?2026h";
    const END: &[u8] = b"\x1b[?2026l";
    const CLEAR: &[u8] = b"\x1b[2J";
    let find_all = |needle: &[u8]| -> Vec<usize> {
        bytes
            .windows(needle.len())
            .enumerate()
            .filter_map(|(i, w)| (w == needle).then_some(i))
            .collect()
    };
    let (begins, ends, clears) = (find_all(BEGIN), find_all(END), find_all(CLEAR));
    let mut events: Vec<(usize, u8)> = begins
        .iter()
        .map(|&i| (i, b'b'))
        .chain(ends.iter().map(|&i| (i, b'e')))
        .chain(clears.iter().map(|&i| (i, b'c')))
        .collect();
    events.sort_unstable();
    let mut in_frame = in_frame;
    if in_frame {
        *uses_sync = true;
    }
    let mut last_closed_end: Option<usize> = None;
    for (pos, kind) in events {
        match kind {
            b'b' => {
                *uses_sync = true;
                in_frame = true;
                last_closed_end = None;
            }
            b'e' => {
                if in_frame {
                    last_closed_end = Some(pos + END.len());
                }
                in_frame = false;
                *awaiting = false;
            }
            _ if *uses_sync && !in_frame => {
                *awaiting = true;
                last_closed_end = None;
            }
            _ => {}
        }
    }
    last_closed_end == Some(bytes.len()) && !in_frame && !*awaiting
}

#[test]
fn clear_opens_frame_matches_multi_scan_reference() {
    let cases: &[&[u8]] = &[
        b"",
        b"y\ny\ny\ny\nplain ascii without any escapes",
        b"\x1b",
        b"\x1b[",
        b"\x1b[2",
        b"\x1b[?2026",
        b"\x1b[2J",
        b"\x1b\x1b[2J",
        b"\x1b[31mred\x1b[0m\x1b[?2026h\x1b[2Jbody\x1b[?2026l\x1b[2J",
        b"\x1b[2J\x1b[?2026h\x1b[2J\x1b[?2026l",
        b"\x1b[?2026l\x1b[2J\x1b[?2026h\x1b[?2026l",
        b"\x1b[?2026h\x1b[?2026h\x1b[2J\x1b[?2026l\x1b[2J\x1b[?2026h",
        b"tail\x1b[?2026hpartial\x1b[?2026",
        b"body\x1b[?2026l",
        b"\x1b[?2026hbody\x1b[?2026ltrailing",
    ];
    for &bytes in cases {
        for in_frame in [false, true] {
            for init_uses in [false, true] {
                for init_await in [false, true] {
                    let (mut u1, mut a1) = (init_uses, init_await);
                    let (mut u2, mut a2) = (init_uses, init_await);
                    let c1 = clear_opens_frame(bytes, in_frame, &mut u1, &mut a1);
                    let c2 = clear_opens_frame_reference(bytes, in_frame, &mut u2, &mut a2);
                    assert_eq!(
                        (u1, a1, c1),
                        (u2, a2, c2),
                        "mismatch for bytes={bytes:?} in_frame={in_frame} init=({init_uses},{init_await})"
                    );
                }
            }
        }
    }
}

#[test]
#[ignore = "manual release benchmark for clear_opens_frame single-pass scan"]
fn bench_b1_clear_opens_frame() {
    use std::hint::black_box;
    use std::time::Instant;

    let plain: Vec<u8> = b"y\n".repeat(32_768); // 64 KiB plain flood chunk
    let sgr: Vec<u8> = b"\x1b[38;5;196mhello world 0123456789\x1b[0m\n".repeat(2_048); // ~70 KiB SGR chunk
    let iters = 4_000usize;

    for (name, chunk) in [("plain_64k", &plain), ("sgr_70k", &sgr)] {
        let t0 = Instant::now();
        let mut acc = 0usize;
        for _ in 0..iters {
            let (mut u, mut a) = (false, false);
            clear_opens_frame_reference(black_box(chunk), false, &mut u, &mut a);
            acc += usize::from(u) + usize::from(a);
        }
        let old_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = Instant::now();
        for _ in 0..iters {
            let (mut u, mut a) = (false, false);
            clear_opens_frame(black_box(chunk), false, &mut u, &mut a);
            acc += usize::from(u) + usize::from(a);
        }
        let new_ms = t1.elapsed().as_secs_f64() * 1000.0;
        black_box(acc);

        let total_mb = (chunk.len() * iters) as f64 / (1024.0 * 1024.0);
        println!(
            "bench_b1_clear_opens_frame [{name}] bytes={} iters={iters}: old={old_ms:.2} ms ({:.1} MiB/s) new={new_ms:.2} ms ({:.1} MiB/s) speedup={:.2}x",
            chunk.len(),
            total_mb / (old_ms / 1000.0),
            total_mb / (new_ms / 1000.0),
            old_ms / new_ms.max(1e-9),
        );
    }
}
