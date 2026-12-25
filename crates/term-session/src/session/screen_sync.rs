//! Protocol capability checks, wire/cell mode conversions, DECSET 2026 clear-hold scanning,
//! VT feed helpers, and double-buffered `Screen` synchronization.

use super::types::SessionShared;
use crate::screen_text;
use glyph_vt::Vt;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use term_cells::{Cell, Modes, MouseFormat, MouseTracking, Screen, StyleEntry};
use termd_client::Modes as WireModes;

/// Blanks every cell, truncates styles to the default blank entry, hides the cursor, clears
/// clusters and hyperlinks, and stamps every row dirty so downstream renderers drop all stale
/// pixels on disconnect.
pub(crate) fn clear_screen_cells(screen: &mut Screen) {
    screen.generation = screen.generation.saturating_add(1);
    screen.cells.fill(Cell::BLANK);
    if screen.styles.is_empty() {
        screen.styles.push(StyleEntry::blank(screen.default_fg));
    } else {
        screen.styles.truncate(1);
    }
    screen.styles_gen = screen.styles_gen.wrapping_add(1);
    screen.row_gen.fill(screen.generation);
    screen.wrapped.fill(false);
    screen.cursor.visible = false;
    screen.clusters.clear();
    screen.hyperlinks.clear();
    screen.link_spans.clear();
}

pub(crate) fn daemon_repaints_after_grow(proto: [u32; 2]) -> bool {
    proto[0] > 1 || (proto[0] == 1 && proto[1] >= 6)
}

pub(crate) fn daemon_speaks_1_11(proto: [u32; 2]) -> bool {
    proto[0] > 1 || (proto[0] == 1 && proto[1] >= 11)
}

/// Merges authoritative `g3d-termd` `EVENT state` `WireModes` onto a `term_cells::Modes`
/// baseline, taking the daemon's protocol version into account.
///
/// On protocol 1.11 (`proto_1_11 == true`), `EVENT state` `WireModes` is authoritative for every
/// mode field including `kitty_keyboard` (`None` means `0`) and exact mouse tracking/format, while
/// preserving only `base.synchronized_output` (which travels on `CELLS.flags.SYNC_ACTIVE` or VT).
/// On protocol 1.10 (`proto_1_11 == false`), delegates to [`merge_wire_modes`], keeping locally
/// parsed `kitty_keyboard` and fine mouse specifics when absent on the wire.
pub fn merge_wire_modes_for_proto(base: Modes, wire: WireModes, proto_1_11: bool) -> Modes {
    if proto_1_11 {
        let mut m = wire_modes_to_cell_modes(wire);
        m.synchronized_output = base.synchronized_output;
        m
    } else {
        merge_wire_modes(base, wire)
    }
}

/// Merges authoritative `g3d-termd` `EVENT state` `WireModes` onto a `term_cells::Modes`
/// baseline.
///
/// A 1.11 daemon names the exact pointer-tracking level, coordinate format and Kitty keyboard
/// flags (`mouse_tracking`, `mouse_format`, `kitty_keyboard`), and those win. Against a 1.10
/// daemon (fields absent) the baseline's locally parsed `kitty_keyboard` and specific
/// `MouseTracking` / `MouseFormat` variants are kept while mouse reporting is active.
pub fn merge_wire_modes(base: Modes, wire: WireModes) -> Modes {
    let mut merged = merge_state_modes(base, wire_modes_to_cell_modes(wire));
    if wire.mouse {
        if let Some(tracking) = wire.mouse_tracking {
            merged.mouse = mouse_tracking_from_wire(tracking);
            merged.mouse_format = wire.mouse_format.map_or(
                if wire.mouse_sgr {
                    MouseFormat::Sgr
                } else {
                    MouseFormat::X10
                },
                mouse_format_from_wire,
            );
        } else if let Some(format) = wire.mouse_format {
            merged.mouse_format = mouse_format_from_wire(format);
        }
    }
    if let Some(kitty) = wire.kitty_keyboard {
        merged.kitty_keyboard = kitty;
    }
    merged
}

fn mouse_tracking_from_wire(t: termd_client::MouseTracking) -> MouseTracking {
    match t {
        termd_client::MouseTracking::X10 => MouseTracking::X10,
        termd_client::MouseTracking::Button => MouseTracking::Button,
        termd_client::MouseTracking::Any => MouseTracking::Any,
        termd_client::MouseTracking::Normal | termd_client::MouseTracking::Unknown => {
            MouseTracking::Normal
        }
    }
}

fn mouse_format_from_wire(f: termd_client::MouseFormat) -> MouseFormat {
    match f {
        termd_client::MouseFormat::Utf8 => MouseFormat::Utf8,
        termd_client::MouseFormat::Sgr => MouseFormat::Sgr,
        termd_client::MouseFormat::Urxvt => MouseFormat::Urxvt,
        termd_client::MouseFormat::SgrPixels => MouseFormat::SgrPixels,
        termd_client::MouseFormat::Unknown => MouseFormat::X10,
    }
}

/// The modes `EVENT state` alone describes (1.11 exact fields when present, 1.10 coarse flags
/// otherwise). `synchronized_output` is never on the wire state; it comes from `SYNC_ACTIVE`.
pub(super) fn wire_modes_to_cell_modes(m: WireModes) -> Modes {
    let mouse = if !m.mouse {
        MouseTracking::Off
    } else {
        m.mouse_tracking
            .map_or(MouseTracking::Normal, mouse_tracking_from_wire)
    };
    let mouse_format = match m.mouse_format {
        Some(f) if m.mouse => mouse_format_from_wire(f),
        _ if m.mouse_sgr => MouseFormat::Sgr,
        _ => MouseFormat::X10,
    };
    Modes {
        alt_screen: m.alt,
        mouse,
        mouse_format,
        bracketed_paste: m.bracketed_paste,
        app_cursor: m.app_cursor,
        focus_events: m.focus,
        kitty_keyboard: m.kitty_keyboard.unwrap_or(0),
        synchronized_output: false,
    }
}

fn merge_state_modes(base: Modes, wire: Modes) -> Modes {
    Modes {
        alt_screen: wire.alt_screen,
        mouse: if wire.mouse != MouseTracking::Off {
            if base.mouse != MouseTracking::Off {
                base.mouse
            } else {
                wire.mouse
            }
        } else {
            MouseTracking::Off
        },
        mouse_format: if wire.mouse_format == MouseFormat::Sgr {
            MouseFormat::Sgr
        } else if wire.mouse != MouseTracking::Off {
            base.mouse_format
        } else {
            MouseFormat::X10
        },
        bracketed_paste: wire.bracketed_paste,
        app_cursor: wire.app_cursor,
        focus_events: wire.focus_events,
        kitty_keyboard: base.kitty_keyboard,
        synchronized_output: base.synchronized_output,
    }
}

pub(super) fn cell_modes_to_wire_modes(m: Modes, mouse_sgr: bool) -> WireModes {
    let mouse_on = m.mouse != MouseTracking::Off;
    WireModes {
        alt: m.alt_screen,
        mouse: mouse_on,
        mouse_sgr: mouse_sgr || m.mouse_format == MouseFormat::Sgr,
        bracketed_paste: m.bracketed_paste,
        app_cursor: m.app_cursor,
        focus: m.focus_events,
        mouse_tracking: match m.mouse {
            MouseTracking::Off => None,
            MouseTracking::X10 => Some(termd_client::MouseTracking::X10),
            MouseTracking::Normal => Some(termd_client::MouseTracking::Normal),
            MouseTracking::Button => Some(termd_client::MouseTracking::Button),
            MouseTracking::Any => Some(termd_client::MouseTracking::Any),
        },
        mouse_format: match m.mouse_format {
            _ if !mouse_on => None,
            MouseFormat::X10 => None,
            MouseFormat::Utf8 => Some(termd_client::MouseFormat::Utf8),
            MouseFormat::Sgr => Some(termd_client::MouseFormat::Sgr),
            MouseFormat::Urxvt => Some(termd_client::MouseFormat::Urxvt),
            MouseFormat::SgrPixels => Some(termd_client::MouseFormat::SgrPixels),
        },
        kitty_keyboard: (m.kitty_keyboard != 0).then_some(m.kitty_keyboard),
    }
}

/// A cells session's `Screen::modes`: everything from `EVENT state`, DECSET 2026 from the last
/// `CELLS` frame's `SYNC_ACTIVE`.
pub(super) fn cells_screen_modes(state_modes: Option<WireModes>, sync_active: bool) -> Modes {
    Modes {
        synchronized_output: sync_active,
        ..state_modes
            .map(wire_modes_to_cell_modes)
            .unwrap_or_default()
    }
}

/// Non-whitespace text on the session's current grid: the local `Vt` for `raw` sessions (it runs
/// ahead of `working_screen` until the next publish), `working_screen` for `cells` sessions.
pub(super) fn current_text_weight(cells_active: bool, working_screen: &Screen, vt: &Vt) -> usize {
    if cells_active {
        screen_text::text_weight(working_screen)
    } else {
        vt_text_weight(vt)
    }
}

pub(super) fn release_clear_hold_on_safety_timeout(
    sync_active: bool,
    uses_sync_frames: &mut bool,
    clear_awaits_frame: &mut bool,
) {
    if *clear_awaits_frame {
        *clear_awaits_frame = false;
        if !sync_active {
            *uses_sync_frames = false;
        }
    }
}

/// Updates DECSET 2026 Option A clear-hold state for one applied `CELLS` frame.
///
/// - Any frame with `SYNC_ACTIVE = 1` latches `uses_sync_frames` and releases a pending clear hold.
/// - Any closing edge (`prev_sync && !next_sync`) releases a pending clear hold.
/// - On a non-lifecycle frame outside `SYNC_ACTIVE`:
///   - if a clear hold is active and the screen now has visible text (e.g. a single-burst
///     `?2026h<redraw>?2026l` whose `SYNC_ACTIVE` already returned to 0), release immediately;
///   - otherwise, if a sync-capable TUI just cleared a non-empty screen to empty, hold presentation
///     until the redraw arrives (or the safety timeout fires).
pub(super) fn step_cells_clear_hold(
    prev_sync: bool,
    next_sync: bool,
    lifecycle: bool,
    prev_has_text: bool,
    next_has_text: bool,
    uses_sync_frames: &mut bool,
    clear_awaits_frame: &mut bool,
) {
    if next_sync {
        *uses_sync_frames = true;
        *clear_awaits_frame = false;
    } else if prev_sync {
        *clear_awaits_frame = false;
    } else if !lifecycle {
        if *clear_awaits_frame {
            if next_has_text {
                *clear_awaits_frame = false;
            }
        } else if *uses_sync_frames && prev_has_text && !next_has_text {
            *clear_awaits_frame = true;
        }
    }
}

/// Scans raw VT output bytes for DEC mode 2026 (`?2026h`/`?2026l`) and screen clears (`\x1b[2J`),
/// updating `uses_sync` and `awaiting`, and returns `true` when `bytes` cleanly closes a DEC 2026
/// synchronized update right at the end of the chunk (with no subsequent open frame or clear hold).
pub(super) fn clear_opens_frame(
    bytes: &[u8],
    mut in_frame: bool,
    uses_sync: &mut bool,
    awaiting: &mut bool,
) -> bool {
    const BEGIN: &[u8] = b"\x1b[?2026h";
    const END: &[u8] = b"\x1b[?2026l";
    const CLEAR: &[u8] = b"\x1b[2J";
    if in_frame {
        *uses_sync = true;
    }
    let mut last_closed_end: Option<usize> = None;
    let mut i = 0;
    while i < bytes.len() {
        let Some(rel) = bytes[i..].iter().position(|&b| b == 0x1b) else {
            break;
        };
        let pos = i + rel;
        let tail = &bytes[pos..];
        if tail.starts_with(BEGIN) {
            *uses_sync = true;
            in_frame = true;
            last_closed_end = None;
            i = pos + BEGIN.len();
        } else if tail.starts_with(END) {
            if in_frame {
                last_closed_end = Some(pos + END.len());
            }
            in_frame = false;
            *awaiting = false;
            i = pos + END.len();
        } else if tail.starts_with(CLEAR) {
            if *uses_sync && !in_frame {
                *awaiting = true;
                last_closed_end = None;
            }
            i = pos + CLEAR.len();
        } else {
            i = pos + 1;
        }
    }
    last_closed_end == Some(bytes.len()) && !in_frame && !*awaiting
}

fn vt_text_weight(vt: &Vt) -> usize {
    let (cols, rows) = (vt.cols(), vt.rows());
    if cols == 0 || rows == 0 {
        return 0;
    }
    vt.text(0, 0, cols - 1, rows - 1)
        .chars()
        .filter(|c| !c.is_whitespace())
        .count()
}

#[inline]
pub(super) fn feed_vt_slice(
    vt: &mut Vt,
    slice: &[u8],
    vt_errors_since_publish: &mut u64,
    shared: &SessionShared,
) {
    vt.feed(slice);
    let errs = vt.take_parse_errors();
    if errs > 0 {
        *vt_errors_since_publish = vt_errors_since_publish.saturating_add(errs);
        shared.counters.vt_errors.fetch_add(errs, Ordering::Relaxed);
    }
}

/// Whether `dst` would show something else than `src`: what a frame draws, so not the modes
/// and not the title (hosts read both from the session, which takes them from the published
/// metadata). The reader's test of whether its screen changed, and the worker's test of
/// whether a screen takes room.
fn screen_needs_sync(src: &Screen, dst: &Screen) -> bool {
    dst.cols != src.cols
        || dst.rows != src.rows
        || dst.styles_gen != src.styles_gen
        || dst.styles.len() != src.styles.len()
        || dst.hyperlinks != src.hyperlinks
        || dst.link_spans != src.link_spans
        || dst.cursor_color != src.cursor_color
        || dst.row_gen != src.row_gen
        || dst.wrapped != src.wrapped
        || dst.cursor != src.cursor
        || dst.default_fg != src.default_fg
        || dst.default_bg != src.default_bg
        || dst.clusters.len() != src.clusters.len()
}

/// Sync `published` into the recycled `back` buffer and swap it into `front` while keeping
/// `front.generation` strictly monotonic on every `screen_changed` (never regressing or colliding
/// with `prev_front_gen`). Returns whether what the screen shows changed.
///
/// The reader's modes and title are `modes` and `title`, the published metadata's, whatever
/// the published screen carries: a publication without a screen leaves the published screen as
/// it is and puts both in the metadata only. A change of either alone is not a change of the
/// screen (no frame draws them from here), so it moves no generation.
pub(super) fn ping_pong_sync_screen(
    published: &Screen,
    modes: Modes,
    title: &str,
    front: &mut Arc<Screen>,
    back: &mut Arc<Screen>,
) -> bool {
    let screen_changed = screen_needs_sync(published, front);
    if !screen_changed && front.modes == modes && front.title == title {
        return false;
    }
    let prev_front_gen = front.generation;
    let dst = Arc::make_mut(back);
    let _ = sync_screen_into(published, title, dst);
    dst.modes = modes;
    if screen_changed {
        dst.generation = dst.generation.max(prev_front_gen.saturating_add(1));
    } else {
        dst.generation = prev_front_gen;
    }
    std::mem::swap(front, back);
    screen_changed
}

pub(super) fn sync_screen_into(src: &Screen, effective_title: &str, dst: &mut Screen) -> bool {
    let dims_changed = dst.cols != src.cols || dst.rows != src.rows;
    let styles_changed = dst.styles_gen != src.styles_gen || dst.styles.len() != src.styles.len();
    let title_changed = dst.title != effective_title;
    let links_changed = dst.hyperlinks != src.hyperlinks || dst.link_spans != src.link_spans;
    let cursor_color_changed = dst.cursor_color != src.cursor_color;
    let grid_changed = dims_changed
        || styles_changed
        || dst.row_gen != src.row_gen
        || dst.wrapped != src.wrapped
        || dst.cursor != src.cursor
        || dst.modes != src.modes
        || dst.default_fg != src.default_fg
        || dst.default_bg != src.default_bg
        || cursor_color_changed
        || links_changed
        || dst.clusters.len() != src.clusters.len();
    if !grid_changed && !title_changed {
        return false;
    }

    if dims_changed {
        dst.cols = src.cols;
        dst.rows = src.rows;
        dst.cells.clear();
        dst.cells.extend_from_slice(&src.cells);
        dst.row_gen.clear();
        dst.row_gen.extend_from_slice(&src.row_gen);
        dst.wrapped.clear();
        dst.wrapped.extend_from_slice(&src.wrapped);
    } else {
        for r in 0..src.rows {
            let idx = usize::from(r);
            if dst.row_gen[idx] != src.row_gen[idx] || dst.wrapped[idx] != src.wrapped[idx] {
                dst.row_mut(r).copy_from_slice(src.row(r));
                dst.row_gen[idx] = src.row_gen[idx];
                dst.wrapped[idx] = src.wrapped[idx];
            }
        }
    }

    if styles_changed {
        dst.styles.clone_from(&src.styles);
        dst.styles_gen = src.styles_gen;
    }

    if dst.clusters.len() > src.clusters.len() || !src.clusters.starts_with(&dst.clusters) {
        dst.clusters.clone_from(&src.clusters);
    } else if dst.clusters.len() < src.clusters.len() {
        dst.clusters
            .extend(src.clusters[dst.clusters.len()..].iter().cloned());
    }
    if links_changed {
        dst.hyperlinks.clone_from(&src.hyperlinks);
        dst.link_spans.clone_from(&src.link_spans);
    }

    dst.generation = if src.generation > dst.generation && src.title == effective_title {
        src.generation
    } else {
        dst.generation.saturating_add(1).max(src.generation)
    };
    dst.cursor = src.cursor;
    dst.modes = src.modes;
    dst.default_fg = src.default_fg;
    dst.default_bg = src.default_bg;
    dst.cursor_color = src.cursor_color;
    if title_changed {
        dst.title.clear();
        dst.title.push_str(effective_title);
    }
    true
}
