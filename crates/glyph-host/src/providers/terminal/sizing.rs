//! Terminal cell geometry, font-size zoom, `SizeConstraints`, and durable resize ownership policy.

use glyph_wm::SizeConstraints;
use term_session::{Role, TakeOptions};

#[cfg(test)]
use super::MockSent;
use super::{TerminalBackend, TerminalProvider};
use crate::live_config::TerminalConfig;

/// Default logical cell pitch `(width, height)` for discrete terminal sizing.
pub const DEFAULT_CELL_SIZE: (f32, f32) = (9.0, 20.0);
/// Default monospace aspect ratio (`MonaspaceNeonVar.ttf`: `1240 / 2290`).
pub const DEFAULT_FONT_ASPECT: f32 = 0.541_484_7;
/// Line-height leading ratio (`20 / 17`) preserving exact `(9.0, 20.0)` at the default `20 px` cell height.
pub const DEFAULT_CELL_LEADING_RATIO: f32 = 20.0 / 17.0;
/// Minimum supported terminal cell height in logical pixels.
pub const MIN_TERMINAL_CELL_HEIGHT: f32 = 12.0;
/// Maximum supported terminal cell height in logical pixels.
pub const MAX_TERMINAL_CELL_HEIGHT: f32 = 48.0;
/// Step size (logical px) for terminal font-size zoom in/out.
pub const TERMINAL_ZOOM_STEP_PX: f32 = 2.0;
pub(super) const MIN_COLS: u16 = 20;
pub(super) const MIN_ROWS: u16 = 6;
pub(super) const MIN_ZOOMED_COLS: u16 = 4;
pub(super) const MIN_ZOOMED_ROWS: u16 = 2;
/// Baseline physical slot floor (`180 × 120 px`) matching `MIN_SPLIT_COL_PX` so zoomed terminals
/// reflow cleanly inside narrow tiled splits instead of overflowing and clipping right columns.
const BASE_MIN_SLOT_WIDTH_PX: f32 = 180.0;
const BASE_MIN_SLOT_HEIGHT_PX: f32 = 120.0;
pub(super) const MAX_COLS: u16 = 1024;
pub(super) const MAX_ROWS: u16 = 512;
pub(super) const DEFAULT_COLS: u16 = 100;
pub(super) const DEFAULT_ROWS: u16 = 32;

/// Derive crisp integer-snapped `(cell_w, cell_h)` from `cell_height_px` and live monospace
/// `font_aspect` (`advance / em_height`), preserving ~`1.18×` line leading so `20 px` with
/// `MonaspaceNeon` (`aspect ≈ 0.5415`) produces exact `(9.0, 20.0)`.
#[must_use]
pub fn derive_terminal_cell_size(cell_height_px: f32, font_aspect: f32) -> (f32, f32) {
    let aspect = if font_aspect.is_finite() && font_aspect > 0.2 && font_aspect <= 1.2 {
        font_aspect
    } else {
        DEFAULT_FONT_ASPECT
    };
    let ch = if cell_height_px.is_finite() {
        cell_height_px
            .clamp(MIN_TERMINAL_CELL_HEIGHT, MAX_TERMINAL_CELL_HEIGHT)
            .round()
    } else {
        DEFAULT_CELL_SIZE.1
    };
    let cw = ((ch / DEFAULT_CELL_LEADING_RATIO) * aspect)
        .round()
        .max(5.0);
    (cw, ch)
}

#[must_use]
fn min_cols_for_cell(cw: f32) -> u16 {
    let cw = cw.max(1.0);
    ((BASE_MIN_SLOT_WIDTH_PX / cw).floor() as u16).clamp(MIN_ZOOMED_COLS, MIN_COLS)
}

#[must_use]
fn min_rows_for_cell(ch: f32) -> u16 {
    let ch = ch.max(1.0);
    ((BASE_MIN_SLOT_HEIGHT_PX / ch).floor() as u16).clamp(MIN_ZOOMED_ROWS, MIN_ROWS)
}

/// Convert a logical compositor configure `(width, height)` into discrete terminal `(cols, rows)`.
#[must_use]
pub fn configure_to_cells(width: f32, height: f32, cell_size: (f32, f32)) -> (u16, u16) {
    let cw = cell_size.0.max(1.0);
    let ch = cell_size.1.max(1.0);
    let w = if width.is_finite() { width } else { 0.0 };
    let h = if height.is_finite() { height } else { 0.0 };
    let min_cols = i64::from(min_cols_for_cell(cw));
    let min_rows = i64::from(min_rows_for_cell(ch));
    let cols = ((w / cw).floor() as i64).clamp(min_cols, i64::from(MAX_COLS)) as u16;
    let rows = ((h / ch).floor() as i64).clamp(min_rows, i64::from(MAX_ROWS)) as u16;
    (cols, rows)
}

/// Build discrete cell [`SizeConstraints`] for a terminal surface.
#[must_use]
pub fn terminal_constraints(cell_size: (f32, f32)) -> SizeConstraints {
    let cw = cell_size.0.max(1.0);
    let ch = cell_size.1.max(1.0);
    SizeConstraints {
        min_width: cw * f32::from(min_cols_for_cell(cw)),
        min_height: ch * f32::from(min_rows_for_cell(ch)),
        max_width: None,
        max_height: None,
        step_x: Some(cw),
        step_y: Some(ch),
        aspect_ratio: None,
    }
}

/// What triggered a resize/take attempt on an attached (`Role::Attach`) terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AttachResizeTrigger {
    /// Layout change (`Configure`, initial `attach`, or `cell_height` change) — focused or
    /// unfocused (sidebar toggle, split, divider drag, move).
    PassiveConfigure,
    /// Explicit user focus into this terminal window (`Focus { focused: true }`).
    ExplicitFocus,
}

/// Durable `take` policy for an attached (`Role::Attach`) terminal — zero transient leases.
///
/// - [`AttachResizeTrigger::PassiveConfigure`] (focused or unfocused layout changes): requests
///   vacant-only durable ownership (`if_vacant: true, transient: false, size: Some((cols, rows))`)
///   so any unowned terminal (including `agents/*` and restored panes) immediately adopts the
///   layout size and stays owned on blur, while leaving actively owned terminals untouched.
/// - [`AttachResizeTrigger::ExplicitFocus`]:
///   - Isolated Stage (`isolated == true`) on a foreign namespace (`home_namespace == false`):
///     stays strictly vacant-only durable (`if_vacant: true, transient: false`) so an isolated
///     Stage never steals durable ownership from the primary Stage.
///   - Home namespace OR primary (`!isolated`) Stage: takes durable ownership
///     (`TakeOptions::default()`, `if_vacant: false, transient: false`).
#[must_use]
pub(crate) fn attach_take_options(
    home_namespace: bool,
    isolated: bool,
    trigger: AttachResizeTrigger,
    cols: u16,
    rows: u16,
) -> TakeOptions {
    let vacant_only = match trigger {
        AttachResizeTrigger::PassiveConfigure => true,
        AttachResizeTrigger::ExplicitFocus => isolated && !home_namespace,
    };
    if vacant_only {
        TakeOptions {
            size: Some((cols, rows)),
            if_vacant: true,
            transient: false,
            ..TakeOptions::default()
        }
    } else {
        TakeOptions::default()
    }
}

/// Per-terminal cell pitch, font-size override, and desired/sent PTY dimensions.
pub(super) struct TerminalSizing {
    /// Authoritative cell pitch (logical px) used for rendering, hit-testing, `desired_cells`,
    /// `SizeConstraints`, and outgoing PTY `send_size` (updated immediately on every zoom or
    /// config change — zero debounce or split staging).
    pub(super) cell_size: (f32, f32),
    /// Live monospace character aspect (`StageFontMetrics::aspect`), used to keep `(cw, ch)` true
    /// when font size changes.
    pub(super) font_aspect: f32,
    /// Optional per-pane font-size override (logical cell height in px, `12..=48`). When `None`,
    /// this terminal follows `config.cell_height`. Stepping or setting back to the current
    /// default clears this back to `None`.
    pub(super) font_size_override: Option<f32>,
    /// Whether `meta.constraints` changed and must be emitted via `SurfaceMessage::UpdateMeta`.
    pub(super) constraints_dirty: bool,
    /// Set when `cell_size` changed so the next `poll()` emits `SurfaceMessage::Commit` with the
    /// updated `committed_size` even if no PTY screen frame arrived yet.
    pub(super) cell_size_dirty: bool,
    /// Synchronous zero-timer staging flag set when `set_config_deferred_resize`,
    /// `set_font_aspect_deferred_resize`, or floating zoom defers `send_size` across one
    /// `drain_wm_effects()` call so layout + font-size edits emit 1 resize instead of 2 and
    /// preserve focused `ExplicitFocus` ownership.
    pub(super) pending_font_size_resize: bool,
    pub(super) last_configure_size: Option<(f32, f32)>,
    pub(super) desired_cells: (u16, u16),
    pub(super) last_sent_cells: (u16, u16),
}

impl TerminalSizing {
    pub(super) fn new(cell_size: (f32, f32)) -> Self {
        Self {
            cell_size,
            font_aspect: DEFAULT_FONT_ASPECT,
            font_size_override: None,
            constraints_dirty: false,
            cell_size_dirty: false,
            pending_font_size_resize: false,
            last_configure_size: None,
            desired_cells: (DEFAULT_COLS, DEFAULT_ROWS),
            last_sent_cells: (DEFAULT_COLS, DEFAULT_ROWS),
        }
    }

    pub(super) fn on_attach(&mut self, already_sized_owner: bool, initial_dims: (u16, u16)) {
        self.cell_size_dirty = false;
        self.pending_font_size_resize = false;
        self.last_sent_cells = if already_sized_owner {
            initial_dims
        } else {
            (0, 0)
        };
    }

    pub(super) fn on_wait(&mut self) {
        self.cell_size_dirty = false;
        self.pending_font_size_resize = false;
    }

    pub(super) fn default_font_px(config_height: f32) -> f32 {
        if config_height.is_finite() {
            config_height
                .clamp(MIN_TERMINAL_CELL_HEIGHT, MAX_TERMINAL_CELL_HEIGHT)
                .round()
        } else {
            DEFAULT_CELL_SIZE.1
        }
    }

    pub(super) fn effective_font_px(&self, config_height: f32) -> f32 {
        let raw = self.font_size_override.unwrap_or(config_height);
        if raw.is_finite() {
            raw.clamp(MIN_TERMINAL_CELL_HEIGHT, MAX_TERMINAL_CELL_HEIGHT)
                .round()
        } else {
            DEFAULT_CELL_SIZE.1
        }
    }
}

impl TerminalProvider {
    /// Apply live terminal behavior settings (`terminal.*` from `StageLiveConfig`).
    ///
    /// When this terminal has no explicit per-pane font-size override (`font_size_override == None`),
    /// changing `config.cell_height` derives integer-snapped `(cell_w, cell_h)` together from
    /// `font_aspect`, marks `constraints_dirty` so `WmState` receives updated `SizeConstraints`,
    /// and reflows `desired_cells` into the fixed window frame immediately.
    pub fn set_config(&mut self, config: TerminalConfig) {
        let height_changed = (config.cell_height - self.config.cell_height).abs() > 1e-3
            && config.cell_height.is_finite()
            && config.cell_height >= MIN_TERMINAL_CELL_HEIGHT;
        self.config = config;
        if height_changed && self.sizing.font_size_override.is_none() {
            let _ = self.apply_effective_cell_size(true);
        }
    }

    /// Update `config`, `cell_size`, and `SizeConstraints` WITHOUT sending a PTY resize yet.
    /// Pair with [`Self::flush_deferred_config_resize`] after `drain_wm_effects()` so editing both
    /// layout (`wm`/`dock`/`titlebar_height`) and `terminal.cell_height` together sends 1 resize.
    pub fn set_config_deferred_resize(&mut self, config: TerminalConfig) -> bool {
        let height_changed = (config.cell_height - self.config.cell_height).abs() > 1e-3
            && config.cell_height.is_finite()
            && config.cell_height >= MIN_TERMINAL_CELL_HEIGHT;
        self.config = config;
        if height_changed && self.sizing.font_size_override.is_none() {
            return self.apply_effective_cell_size(false);
        }
        false
    }

    /// Flush a synchronously deferred font-size resize after `drain_wm_effects()` for any terminal
    /// that did not already receive a `Configure` matching the new `cell_size`.
    pub fn flush_deferred_config_resize(&mut self) {
        if std::mem::take(&mut self.sizing.pending_font_size_resize) {
            if let Some((w, h)) = self.sizing.last_configure_size {
                self.sizing.desired_cells = configure_to_cells(w, h, self.sizing.cell_size);
                self.send_size(self.font_size_resize_trigger());
            }
        }
    }

    /// Update the live monospace font aspect (`StageFontMetrics::aspect`) so zoomed cell widths
    /// stay aspect-true for the active font family.
    pub fn set_font_aspect(&mut self, aspect: f32) -> bool {
        self.set_font_aspect_inner(aspect, true)
    }

    /// Like [`Self::set_font_aspect`], without sending a PTY resize yet (paired with
    /// [`Self::flush_deferred_config_resize`]).
    pub fn set_font_aspect_deferred_resize(&mut self, aspect: f32) -> bool {
        self.set_font_aspect_inner(aspect, false)
    }

    fn set_font_aspect_inner(&mut self, aspect: f32, send_immediately: bool) -> bool {
        if !aspect.is_finite() || aspect <= 0.2 || aspect > 1.2 {
            return false;
        }
        if (aspect - self.sizing.font_aspect).abs() <= 1e-4 {
            return false;
        }
        self.sizing.font_aspect = aspect;
        self.apply_effective_cell_size(send_immediately)
    }

    /// Trigger used when a font-size change resizes this terminal: focused `Role::Attach`
    /// terminals take durable ownership (`ExplicitFocus`, `if_vacant: false`, except isolated
    /// foreign namespaces which stay vacant-only) so user font-size changes always take effect on
    /// the focused pane; unfocused terminals keep `PassiveConfigure` (`if_vacant: true`) so
    /// background Settings edits never steal ownership from another viewer.
    pub(super) fn font_size_resize_trigger(&self) -> AttachResizeTrigger {
        if self.focused {
            AttachResizeTrigger::ExplicitFocus
        } else {
            AttachResizeTrigger::PassiveConfigure
        }
    }

    /// Current effective terminal font size (cell height in logical px): per-pane override when
    /// set, else `config.cell_height`.
    #[must_use]
    pub fn effective_font_px(&self) -> f32 {
        self.sizing.effective_font_px(self.config.cell_height)
    }

    /// Per-pane saved font size override (logical px), or `None` when following Settings default.
    #[must_use]
    pub const fn font_size_override(&self) -> Option<f32> {
        self.sizing.font_size_override
    }

    /// Current desired `(cols, rows)` computed for the window's configured content area.
    #[must_use]
    pub const fn desired_cells(&self) -> (u16, u16) {
        self.sizing.desired_cells
    }

    /// Logical cell pitch `(cw, ch)` for rendering, pointer/link hit-testing, `desired_cells`,
    /// `SizeConstraints`, and outgoing PTY resizes.
    #[must_use]
    pub fn cell_size(&self) -> (f32, f32) {
        self.sizing.cell_size
    }

    /// Current committed pixel size of the displayed screen at `cell_size`.
    #[must_use]
    pub fn displayed_pixel_size(&self) -> (f32, f32) {
        (
            f32::from(self.cached_screen.cols) * self.sizing.cell_size.0,
            f32::from(self.cached_screen.rows) * self.sizing.cell_size.1,
        )
    }

    /// Set (or clear with `None`) this terminal's per-pane font size override immediately.
    ///
    /// If `override_px` equals the current global default (`self.config.cell_height`), the
    /// per-pane override is cleared back to `None` so subsequent Settings `terminal.cell_height`
    /// changes continue resizing this terminal.
    pub fn set_font_size_override(&mut self, override_px: Option<f32>) -> bool {
        self.set_font_size_override_inner(override_px, true)
    }

    pub(crate) fn set_font_size_override_inner(
        &mut self,
        override_px: Option<f32>,
        send_immediately: bool,
    ) -> bool {
        let default_px = TerminalSizing::default_font_px(self.config.cell_height);
        let normalized = override_px
            .filter(|v| v.is_finite())
            .map(|v| {
                v.clamp(MIN_TERMINAL_CELL_HEIGHT, MAX_TERMINAL_CELL_HEIGHT)
                    .round()
            })
            .filter(|&v| (v - default_px).abs() >= 0.01);
        let override_changed = match (self.sizing.font_size_override, normalized) {
            (Some(a), Some(b)) => (a - b).abs() > 1e-3,
            (None, None) => false,
            _ => true,
        };
        self.sizing.font_size_override = normalized;
        let cell_changed = self.apply_effective_cell_size(send_immediately);
        override_changed || cell_changed
    }

    /// Step this terminal's font size by `delta_px` (e.g. `+2.0` / `-2.0`) immediately with zero
    /// debounce timer. Stepping back onto `self.config.cell_height` clears `font_size_override`
    /// to `None`.
    #[cfg(test)]
    pub fn step_font_size(&mut self, delta_px: f32) -> (bool, f32) {
        self.step_font_size_detailed(delta_px, true)
    }

    pub(crate) fn step_font_size_detailed(
        &mut self,
        delta_px: f32,
        send_immediately: bool,
    ) -> (bool, f32) {
        let cur = self.effective_font_px();
        let next = (cur + delta_px)
            .clamp(MIN_TERMINAL_CELL_HEIGHT, MAX_TERMINAL_CELL_HEIGHT)
            .round();
        let changed = self.set_font_size_override_inner(Some(next), send_immediately);
        (changed, self.effective_font_px())
    }

    /// Clear any per-pane font-size override so this terminal tracks `config.cell_height` again
    /// immediately.
    #[cfg(test)]
    pub fn reset_font_size(&mut self) -> (bool, f32) {
        self.reset_font_size_detailed(true)
    }

    pub(crate) fn reset_font_size_detailed(&mut self, send_immediately: bool) -> (bool, f32) {
        let changed = self.set_font_size_override_inner(None, send_immediately);
        (changed, self.effective_font_px())
    }

    fn apply_effective_cell_size(&mut self, send_immediately: bool) -> bool {
        let next_cell =
            derive_terminal_cell_size(self.effective_font_px(), self.sizing.font_aspect);
        let changed = (next_cell.0 - self.sizing.cell_size.0).abs() > 1e-3
            || (next_cell.1 - self.sizing.cell_size.1).abs() > 1e-3;
        if !changed {
            return false;
        }
        self.sizing.cell_size = next_cell;
        self.meta.constraints = terminal_constraints(self.sizing.cell_size);
        self.sizing.constraints_dirty = true;
        self.sizing.cell_size_dirty = true;
        self.kept_dirty = true;
        if let Some((w, h)) = self.sizing.last_configure_size {
            self.sizing.desired_cells = configure_to_cells(w, h, self.sizing.cell_size);
        }
        if let Some(opts) = self.unborn.as_deref_mut() {
            opts.cols = self.sizing.desired_cells.0;
            opts.rows = self.sizing.desired_cells.1;
        }
        if self.sizing.last_configure_size.is_some() {
            if send_immediately {
                self.sizing.pending_font_size_resize = false;
                self.send_size(self.font_size_resize_trigger());
            } else {
                self.sizing.pending_font_size_resize = true;
            }
        }
        true
    }

    /// Sends the window's size to termd using durable ownership only (zero transient leases):
    /// - `Role::Watch`: read-only, never resizes.
    /// - `Role::Own`: always resizes directly on every size change (focused or unfocused).
    /// - `Role::Attach`:
    ///   - `PassiveConfigure` (focused or unfocused): attempts vacant-only durable `take`
    ///     (`if_vacant: true, transient: false, size: Some((cols, rows))`).
    ///   - `ExplicitFocus`: attempts durable `take` (`TakeOptions::default()`), except isolated
    ///     foreign-namespace terminals which stay strictly vacant-only durable.
    pub(super) fn send_size(&mut self, trigger: AttachResizeTrigger) {
        let (cols, rows) = self.sizing.desired_cells;
        match &mut self.backend {
            TerminalBackend::Live(session) => match session.role() {
                Role::Watch => {}
                Role::Own => {
                    if (cols, rows) == self.sizing.last_sent_cells {
                        return;
                    }
                    session.send_resize(cols, rows);
                    self.sizing.last_sent_cells = (cols, rows);
                }
                Role::Attach => {
                    if trigger == AttachResizeTrigger::ExplicitFocus {
                        self.sizing.last_sent_cells = (0, 0);
                    }
                    if (cols, rows) == self.sizing.last_sent_cells {
                        return;
                    }
                    let opts = attach_take_options(
                        self.home_namespace,
                        self.isolated,
                        trigger,
                        cols,
                        rows,
                    );
                    session.send_take_and_resize_with(cols, rows, opts);
                    self.sizing.last_sent_cells = (cols, rows);
                }
            },
            TerminalBackend::Waiting { .. } => {}
            #[cfg(test)]
            TerminalBackend::Mock { role, sent, .. } => match *role {
                Role::Watch => {}
                Role::Own => {
                    if (cols, rows) == self.sizing.last_sent_cells {
                        return;
                    }
                    sent.push(MockSent::Resize(cols, rows));
                    self.sizing.last_sent_cells = (cols, rows);
                }
                Role::Attach => {
                    if trigger == AttachResizeTrigger::ExplicitFocus {
                        self.sizing.last_sent_cells = (0, 0);
                    }
                    if (cols, rows) == self.sizing.last_sent_cells {
                        return;
                    }
                    let opts = attach_take_options(
                        self.home_namespace,
                        self.isolated,
                        trigger,
                        cols,
                        rows,
                    );
                    sent.push(MockSent::TakeAndResize(cols, rows, opts));
                    self.sizing.last_sent_cells = (cols, rows);
                }
            },
        }
    }
}
