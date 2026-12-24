//! Pointer capture, cell/word/line/block text selection, clipboard drains, scrollback selection
//! synchronization, and pointer button/motion/release dispatch for [`TerminalProvider`].

use std::time::{Duration, Instant};

use glyph_port::{Modifiers, MouseButton};
use term_cells::{MouseTracking, Screen};
use term_session::{
    ClipboardWrite, Mouse, MouseAction, MouseButton as WireMouseButton, ScrollDetentAccum,
    SelectionBounds, SelectionMode, TerminalSelection,
};

use super::input::{wire_mod_names, wire_mouse_button};
use super::TerminalProvider;

/// Minimum pointer travel (logical px) before a left press begins a cell selection drag.
pub const DRAG_SLOP_PX: f32 = 4.0;
/// Maximum interval between consecutive left presses on the same cell to count as a multi-click.
const MULTI_CLICK_TIMEOUT: Duration = Duration::from_millis(400);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum PointerCapture {
    None,
    /// Press was forwarded to a `MouseTracking` TUI.
    Tui(MouseButton),
    /// Press on an unfocused `MouseTracking` TUI: suppressed until release so clicking to focus
    /// never injects a stray click into the TUI.
    SuppressedUnfocused(MouseButton),
    /// Left press waiting to cross [`DRAG_SLOP_PX`] before beginning cell selection.
    SelectionArmed {
        start_px: (f32, f32),
        start_frac: (f64, f64),
        block: bool,
    },
    /// Active drag selection (Cell, Word, or Line).
    Selecting,
}

/// Pointer capture, multi-click, and scroll detent accumulator state for one terminal.
pub(super) struct PointerInputState {
    pub(super) scroll_accum: ScrollDetentAccum,
    pub(super) capture: PointerCapture,
    pub(super) last_mouse_cell: Option<(u16, u16)>,
    pub(super) last_click_at: Option<Instant>,
    pub(super) last_click_cell: Option<(u16, u16)>,
    pub(super) click_count: u8,
}

impl PointerInputState {
    pub(super) fn new() -> Self {
        Self {
            scroll_accum: ScrollDetentAccum::new(),
            capture: PointerCapture::None,
            last_mouse_cell: None,
            last_click_at: None,
            last_click_cell: None,
            click_count: 0,
        }
    }

    pub(super) fn reset_capture(&mut self) {
        self.capture = PointerCapture::None;
        self.last_mouse_cell = None;
    }

    pub(super) fn is_selecting_or_armed(&self) -> bool {
        matches!(
            self.capture,
            PointerCapture::SelectionArmed { .. } | PointerCapture::Selecting
        )
    }
}

/// Text selection, scrollback alignment, and pending clipboard actions for one terminal.
pub(super) struct SelectionClipboardState {
    pub(super) selection: TerminalSelection,
    pub(super) dirty: bool,
    pub(super) displayed_scrollback_offset: u64,
    pub(super) pending_scrollback_shift: bool,
    pub(super) last_alt_screen: bool,
    pub(super) pending_copy_on_select: Option<String>,
    pub(super) pending_middle_paste: bool,
    pub(super) pending_clipboard_writes: Vec<ClipboardWrite>,
}

impl SelectionClipboardState {
    pub(super) fn new() -> Self {
        Self {
            selection: TerminalSelection::new(),
            dirty: false,
            displayed_scrollback_offset: 0,
            pending_scrollback_shift: false,
            last_alt_screen: false,
            pending_copy_on_select: None,
            pending_middle_paste: false,
            pending_clipboard_writes: Vec::new(),
        }
    }

    pub(super) fn on_attach(&mut self, scrollback_offset: u64, alt_screen: bool) {
        self.displayed_scrollback_offset = scrollback_offset;
        self.pending_scrollback_shift = false;
        self.last_alt_screen = alt_screen;
        self.clear();
    }

    pub(super) fn on_wait(&mut self) {
        self.displayed_scrollback_offset = 0;
        self.pending_scrollback_shift = false;
        self.last_alt_screen = false;
    }

    pub(super) fn clear(&mut self) -> bool {
        if self.selection.clear() {
            self.dirty = true;
            true
        } else {
            false
        }
    }

    pub(super) fn sync_alt_screen(&mut self, alt_screen: bool) {
        if alt_screen != self.last_alt_screen {
            self.last_alt_screen = alt_screen;
            self.clear();
        }
    }

    pub(super) fn on_screen_resized(&mut self, scrollback_offset: u64) {
        self.displayed_scrollback_offset = scrollback_offset;
        self.pending_scrollback_shift = false;
        self.clear();
    }

    pub(super) fn sync_after_poll(
        &mut self,
        screen: &Screen,
        scrollback_offset: u64,
        fill_delta: Option<&term_session::ScreenFillDelta>,
    ) {
        if sync_selection_after_screen_poll(
            &mut self.selection,
            screen,
            &mut self.displayed_scrollback_offset,
            &mut self.pending_scrollback_shift,
            scrollback_offset,
            fill_delta,
        ) {
            self.dirty = true;
        }
    }
}

/// Synchronize an active [`TerminalSelection`] across one `TerminalProvider::poll()` tick.
///
/// `WorkerControl::ViewReply` (which updates `scrollback_offset`) and the matching whole-screen
/// `CELLS FULL`/`REPAINT` (stamped `delta.scrollback_repaint == true`) arrive on separate queues
/// and may publish on different ticks in either order. This state machine keeps selection locked
/// to the actually displayed screen in all three orderings (same-tick, `ViewReply`-first, and
/// `FULL`-first) without falsely clearing or misaligning the selection.
pub(super) fn sync_selection_after_screen_poll(
    selection: &mut TerminalSelection,
    screen: &Screen,
    displayed_scrollback_offset: &mut u64,
    pending_scrollback_shift: &mut bool,
    scrollback_offset: u64,
    fill_delta: Option<&term_session::ScreenFillDelta>,
) -> bool {
    if fill_delta.is_some_and(|d| d.resized) {
        *displayed_scrollback_offset = scrollback_offset;
        *pending_scrollback_shift = false;
        return selection.clear();
    }

    let scrollback_repaint = fill_delta.is_some_and(|d| d.scrollback_repaint);
    if scrollback_repaint {
        if scrollback_offset != *displayed_scrollback_offset {
            let dirty = selection.shift_for_scrollback(
                *displayed_scrollback_offset,
                scrollback_offset,
                screen.rows,
            );
            *displayed_scrollback_offset = scrollback_offset;
            *pending_scrollback_shift = false;
            return dirty;
        }
        // The scrolled screen frame landed before `ViewReply` updated `scrollback_offset`:
        // hold the selection across this viewport repaint and shift once `ViewReply` arrives.
        *pending_scrollback_shift = true;
        return false;
    }

    if *pending_scrollback_shift && scrollback_offset != *displayed_scrollback_offset {
        let dirty = selection.shift_for_scrollback(
            *displayed_scrollback_offset,
            scrollback_offset,
            screen.rows,
        );
        *displayed_scrollback_offset = scrollback_offset;
        *pending_scrollback_shift = false;
        return dirty;
    }

    // If `ViewReply` landed first (before the scrolled `FULL`/`REPAINT`), wait for the matching
    // `scrollback_repaint` screen update so selection never misaligns against the old screen.
    if scrollback_offset != *displayed_scrollback_offset {
        return false;
    }

    if let Some(delta) = fill_delta {
        return selection.sync_after_fill(screen, delta);
    }
    false
}

impl TerminalProvider {
    /// Current non-empty visible selection bounds in cell coordinates (`None` when empty).
    #[must_use]
    pub fn selection_bounds(&self) -> Option<SelectionBounds> {
        self.selection.selection.bounds()
    }

    /// True when this terminal currently has a non-empty text selection.
    #[must_use]
    pub fn has_selection(&self) -> bool {
        !self.selection.selection.is_empty()
    }

    /// Clear any active text selection. Returns `true` when a visible selection was cleared.
    pub fn clear_selection(&mut self) -> bool {
        self.selection.clear()
    }

    /// Copy the active selection text and automatically clear the selection highlight.
    /// Returns `None` when no text is selected.
    pub fn copy_and_clear_selection(&mut self) -> Option<String> {
        if !self.has_selection() {
            return None;
        }
        let text = self.selection.selection.text(&self.cached_screen);
        self.clear_selection();
        (!text.is_empty()).then_some(text)
    }

    /// Drain whether the visual selection changed since the last render / check.
    pub fn take_selection_dirty(&mut self) -> bool {
        std::mem::take(&mut self.selection.dirty)
    }

    /// Drain any finalized selection text queued by `terminal.copy_on_select`.
    pub fn take_copy_on_select(&mut self) -> Option<String> {
        self.selection.pending_copy_on_select.take()
    }

    /// Drain whether a middle-click requested a Linux `PRIMARY` paste into this terminal.
    pub fn take_middle_paste_request(&mut self) -> bool {
        std::mem::take(&mut self.selection.pending_middle_paste)
    }

    /// Drain any `OSC 52` clipboard writes accepted while `terminal.osc52_clipboard` is enabled.
    pub fn take_clipboard_writes(&mut self) -> Vec<ClipboardWrite> {
        std::mem::take(&mut self.selection.pending_clipboard_writes)
    }

    #[cfg(test)]
    pub(crate) fn push_clipboard_write_for_test(&mut self, write: ClipboardWrite) {
        if self.config.osc52_clipboard {
            self.selection.pending_clipboard_writes.push(write);
        }
    }

    /// Whether hovering this terminal should display an I-beam text cursor (`CursorIcon::Text`):
    /// true when the terminal handles clicks as text selection (no TUI mouse tracking, `Shift`
    /// bypass held, or currently dragging a selection).
    #[must_use]
    pub fn wants_text_cursor(&self, mods: Modifiers) -> bool {
        if self.pointer.is_selecting_or_armed() {
            return true;
        }
        self.backend_modes().mouse == MouseTracking::Off || mods.shift
    }

    pub(super) fn px_to_frac_cell(&self, x: f32, y: f32) -> (f64, f64) {
        let cw = f64::from(self.sizing.cell_size.0.max(1.0));
        let ch = f64::from(self.sizing.cell_size.1.max(1.0));
        let fx = if x.is_finite() {
            f64::from(x.max(0.0)) / cw
        } else {
            0.0
        };
        let fy = if y.is_finite() {
            f64::from(y.max(0.0)) / ch
        } else {
            0.0
        };
        (fx, fy)
    }

    pub(super) fn frac_cell_to_cell(&self, fx: f64, fy: f64) -> (u16, u16) {
        let max_col = self.cached_screen.cols.saturating_sub(1);
        let max_row = self.cached_screen.rows.saturating_sub(1);
        let col = (fx.floor() as u64).min(u64::from(max_col)) as u16;
        let row = (fy.floor() as u64).min(u64::from(max_row)) as u16;
        (col, row)
    }

    pub(super) fn handle_pointer_press(
        &mut self,
        button: MouseButton,
        px: (f32, f32),
        frac: (f64, f64),
        cell: (u16, u16),
        mods: Modifiers,
        now: Instant,
    ) {
        let mouse_tracking = self.backend_modes().mouse;
        let send_to_tui = mouse_tracking != MouseTracking::Off && !mods.shift;
        if send_to_tui {
            if !self.focused {
                // Click-to-focus on an unfocused MouseTracking TUI must never inject a stray click.
                self.pointer.capture = PointerCapture::SuppressedUnfocused(button);
                if button == MouseButton::Left {
                    self.clear_selection();
                }
                return;
            }
            let Some(handle) = self.backend_handle() else {
                return;
            };
            self.pointer.capture = PointerCapture::Tui(button);
            self.pointer.last_mouse_cell = Some(cell);
            if button == MouseButton::Left {
                self.clear_selection();
            }
            self.send_wire_mouse(Mouse {
                handle,
                action: MouseAction::Press,
                button: wire_mouse_button(button),
                col: f64::from(cell.0),
                row: f64::from(cell.1),
                mods: wire_mod_names(mods),
            });
            return;
        }

        match button {
            MouseButton::Middle => {
                if self.backend_handle().is_some() {
                    self.selection.pending_middle_paste = true;
                }
            }
            MouseButton::Left => {
                let same_cell_multiclick = self
                    .pointer
                    .last_click_at
                    .is_some_and(|t| now.saturating_duration_since(t) <= MULTI_CLICK_TIMEOUT)
                    && self.pointer.last_click_cell == Some(cell);
                let block = mods.alt && mods.super_key;
                if mods.shift
                    && !block
                    && !same_cell_multiclick
                    && !self.selection.selection.is_empty()
                {
                    if self
                        .selection
                        .selection
                        .extend(&self.cached_screen, frac.0, frac.1)
                    {
                        self.selection.dirty = true;
                    }
                    self.pointer.capture = PointerCapture::Selecting;
                    self.pointer.last_click_at = Some(now);
                    self.pointer.last_click_cell = Some(cell);
                    self.pointer.click_count = 1;
                    return;
                }

                if same_cell_multiclick {
                    self.pointer.click_count = if self.pointer.click_count >= 3 {
                        1
                    } else {
                        self.pointer.click_count + 1
                    };
                } else {
                    self.pointer.click_count = 1;
                }
                self.pointer.last_click_at = Some(now);
                self.pointer.last_click_cell = Some(cell);

                match self.pointer.click_count {
                    2 => {
                        self.selection.selection.start(
                            &self.cached_screen,
                            frac.0,
                            frac.1,
                            SelectionMode::Word,
                            false,
                        );
                        self.selection.dirty = true;
                        self.pointer.capture = PointerCapture::Selecting;
                    }
                    3 => {
                        self.selection.selection.start(
                            &self.cached_screen,
                            frac.0,
                            frac.1,
                            SelectionMode::Line,
                            false,
                        );
                        self.selection.dirty = true;
                        self.pointer.capture = PointerCapture::Selecting;
                    }
                    _ => {
                        self.clear_selection();
                        self.pointer.capture = PointerCapture::SelectionArmed {
                            start_px: px,
                            start_frac: frac,
                            block,
                        };
                    }
                }
            }
            MouseButton::Right | MouseButton::Other(_) => {}
        }
    }

    pub(super) fn handle_pointer_motion(
        &mut self,
        px: (f32, f32),
        frac: (f64, f64),
        cell: (u16, u16),
        mods: Modifiers,
    ) {
        match self.pointer.capture {
            PointerCapture::SuppressedUnfocused(_) => {}
            PointerCapture::SelectionArmed {
                start_px,
                start_frac,
                block,
            } => {
                let dx = px.0 - start_px.0;
                let dy = px.1 - start_px.1;
                if dx.hypot(dy) >= DRAG_SLOP_PX {
                    self.selection.selection.start(
                        &self.cached_screen,
                        start_frac.0,
                        start_frac.1,
                        SelectionMode::Cell,
                        block,
                    );
                    self.selection
                        .selection
                        .extend(&self.cached_screen, frac.0, frac.1);
                    self.selection.dirty = true;
                    self.pointer.capture = PointerCapture::Selecting;
                }
            }
            PointerCapture::Selecting => {
                if self
                    .selection
                    .selection
                    .extend(&self.cached_screen, frac.0, frac.1)
                {
                    self.selection.dirty = true;
                }
            }
            PointerCapture::Tui(button) => {
                let tracking = self.backend_modes().mouse;
                if !matches!(tracking, MouseTracking::Button | MouseTracking::Any) {
                    return;
                }
                if self.pointer.last_mouse_cell == Some(cell) {
                    return;
                }
                let Some(handle) = self.backend_handle() else {
                    return;
                };
                self.pointer.last_mouse_cell = Some(cell);
                self.send_wire_mouse(Mouse {
                    handle,
                    action: MouseAction::Move,
                    button: wire_mouse_button(button),
                    col: f64::from(cell.0),
                    row: f64::from(cell.1),
                    mods: wire_mod_names(mods),
                });
            }
            PointerCapture::None => {
                if self.backend_modes().mouse == MouseTracking::Any && !mods.shift {
                    if self.pointer.last_mouse_cell == Some(cell) {
                        return;
                    }
                    let Some(handle) = self.backend_handle() else {
                        return;
                    };
                    self.pointer.last_mouse_cell = Some(cell);
                    self.send_wire_mouse(Mouse {
                        handle,
                        action: MouseAction::Move,
                        button: WireMouseButton::None,
                        col: f64::from(cell.0),
                        row: f64::from(cell.1),
                        mods: wire_mod_names(mods),
                    });
                }
            }
        }
    }

    pub(super) fn handle_pointer_release(
        &mut self,
        button: MouseButton,
        cell: (u16, u16),
        mods: Modifiers,
    ) {
        match self.pointer.capture {
            PointerCapture::SuppressedUnfocused(b) if b == button => {
                self.pointer.capture = PointerCapture::None;
            }
            PointerCapture::SelectionArmed { .. } if button == MouseButton::Left => {
                self.pointer.capture = PointerCapture::None;
            }
            PointerCapture::Selecting if button == MouseButton::Left => {
                self.pointer.capture = PointerCapture::None;
                if self.config.copy_on_select {
                    let text = self.selection.selection.text(&self.cached_screen);
                    if !text.is_empty() {
                        self.selection.pending_copy_on_select = Some(text);
                    }
                }
            }
            PointerCapture::Tui(b) if b == button => {
                self.pointer.capture = PointerCapture::None;
                self.pointer.last_mouse_cell = Some(cell);
                if !matches!(
                    self.backend_modes().mouse,
                    MouseTracking::Off | MouseTracking::X10
                ) {
                    if let Some(handle) = self.backend_handle() {
                        self.send_wire_mouse(Mouse {
                            handle,
                            action: MouseAction::Release,
                            button: wire_mouse_button(button),
                            col: f64::from(cell.0),
                            row: f64::from(cell.1),
                            mods: wire_mod_names(mods),
                        });
                    }
                }
            }
            _ => {}
        }
    }
}
