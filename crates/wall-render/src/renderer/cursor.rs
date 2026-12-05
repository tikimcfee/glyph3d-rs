//! The terminal cursor: its blink state and the flags packed for `wall_cells.wgsl`.

use std::time::{Duration, Instant};

use term_cells::{CursorShape, Screen};

use super::{TerminalDraw, WallRenderer};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BlinkTarget {
    terminal_id: u64,
    col: u16,
    row: u16,
    shape: CursorShape,
}

#[derive(Clone, Debug)]
pub(super) struct CursorBlinkState {
    anchor: Option<Instant>,
    target: Option<BlinkTarget>,
    pub(super) visible: bool,
}

impl Default for CursorBlinkState {
    fn default() -> Self {
        Self {
            anchor: None,
            target: None,
            visible: true,
        }
    }
}

impl CursorBlinkState {
    pub(super) fn update(
        &mut self,
        terminals: &[TerminalDraw<'_>],
        half_period_ms: u32,
        now: Instant,
    ) -> Option<Instant> {
        if half_period_ms == 0 {
            self.anchor = None;
            self.target = None;
            self.visible = true;
            return None;
        }

        let target = terminals.iter().find_map(|d| {
            let cur = d.screen.cursor;
            if d.focused
                && cur.visible
                && cur.blink
                && cur.col < d.screen.cols
                && cur.row < d.screen.rows
            {
                Some(BlinkTarget {
                    terminal_id: d.id,
                    col: cur.col,
                    row: cur.row,
                    shape: cur.shape,
                })
            } else {
                None
            }
        });

        let Some(target) = target else {
            self.anchor = None;
            self.target = None;
            self.visible = true;
            return None;
        };

        if self.target != Some(target) {
            self.target = Some(target);
            self.anchor = Some(now);
        }

        let anchor = *self.anchor.get_or_insert(now);
        let period_ns = u128::from(half_period_ms) * 1_000_000u128;
        let elapsed_ns = now.saturating_duration_since(anchor).as_nanos();
        let phase = elapsed_ns / period_ns;
        self.visible = (phase & 1) == 0;
        let next_offset_ns = (phase + 1).saturating_mul(period_ns);
        let next_offset = Duration::new(
            (next_offset_ns / 1_000_000_000u128).min(u128::from(u64::MAX)) as u64,
            (next_offset_ns % 1_000_000_000u128) as u32,
        );
        anchor.checked_add(next_offset)
    }
}

const CURSOR_VISIBLE_FLAG: u32 = 1 << 0;
const CURSOR_SOLID_BLOCK_FLAG: u32 = 1 << 3;

pub(super) fn cursor_drawn_now(draw: &TerminalDraw<'_>, blink_on: bool) -> bool {
    let cur = draw.screen.cursor;
    cur.visible
        && cur.col < draw.screen.cols
        && cur.row < draw.screen.rows
        && (!draw.focused || !cur.blink || blink_on)
}

pub(super) fn cursor_is_solid_block(draw: &TerminalDraw<'_>, blink_on: bool) -> bool {
    cursor_drawn_now(draw, blink_on)
        && draw.focused
        && draw.screen.cursor.shape == CursorShape::Block
}

/// Resolve the cursor's anchor column and column span `(col, span_cols)`.
///
/// When the cursor lands on the trailing half (`width == 0`) of a 2-column wide
/// character, snap back to its leading cell so the cursor covers the full glyph
/// rather than splitting it. At the right margin, clamp `span_cols` to the
/// remaining columns so a last-column wide cell never overflows the panel.
pub(super) fn resolved_cursor_cell(screen: &Screen) -> (u16, u32) {
    let cur = screen.cursor;
    if cur.col >= screen.cols || cur.row >= screen.rows {
        return (cur.col, 1);
    }
    let row = screen.row(cur.row);
    let cell = row[cur.col as usize];
    if cell.width == 0 && cur.col > 0 && row[cur.col as usize - 1].width == 2 {
        let head = cur.col - 1;
        let avail = u32::from(screen.cols - head);
        (head, 2u32.min(avail).max(1))
    } else if cell.width == 2 {
        let avail = u32::from(screen.cols - cur.col);
        (cur.col, 2u32.min(avail).max(1))
    } else {
        (cur.col, 1)
    }
}

pub(super) fn pack_cursor_flags(draw: &TerminalDraw<'_>, blink_on: bool, span_cols: u32) -> u32 {
    let cur = draw.screen.cursor;
    let drawn = cursor_drawn_now(draw, blink_on);
    let solid_block = cursor_is_solid_block(draw, blink_on);
    let shape = match cur.shape {
        CursorShape::Block => 0u32,
        CursorShape::Bar => 1u32,
        CursorShape::Underline => 2u32,
    };
    let span = if drawn { span_cols.clamp(1, 2) } else { 1u32 };
    let mut flags = (shape << 1) | (span << 4);
    if drawn {
        flags |= CURSOR_VISIBLE_FLAG;
    }
    if solid_block {
        flags |= CURSOR_SOLID_BLOCK_FLAG;
    }
    flags
}

impl WallRenderer {
    /// Advance the renderer's cursor-blink phase to `now` for `terminals` and return
    /// the instant of the next phase change, or `None` if no focused visible terminal
    /// has a blinking cursor (or `style.cursor_blink_ms == 0`).
    ///
    /// Call before [`Self::render`] / [`Self::prepare`] in an on-demand event loop and
    /// schedule a redraw at the returned deadline. Unfocused cursors stay hollow and
    /// never blink; moving the cursor, changing its shape, or switching focus resets
    /// the phase solid-on so typing never hides the cursor mid-stroke.
    pub fn next_cursor_blink(
        &mut self,
        terminals: &[TerminalDraw<'_>],
        now: Instant,
    ) -> Option<Instant> {
        self.cursor_blink
            .update(terminals, self.style.cursor_blink_ms, now)
    }

    /// Whether a blinking focused cursor is currently in its visible (lit) phase.
    pub fn cursor_blink_visible(&self) -> bool {
        self.cursor_blink.visible
    }
}
