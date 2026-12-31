//! Reusable native pixel-smooth scroll controller for GPU-clipped HUD overlays, lists,
//! documents, chat streams, and terminal scrollback.
//!
//! Supports both top-anchored views ([`ScrollAnchor::Top`], e.g. menus, command palettes,
//! settings, file viewers) and bottom-anchored views ([`ScrollAnchor::Bottom`], e.g. agent chat
//! streams and terminal scrollback where `offset_px == 0.0` pins the viewport to the live
//! bottom).
//!
//! Input policy:
//! - **Trackpad / continuous pixel scroll (`on_pixel_delta`)**: 100% direct 1:1 zero-lag pixel
//!   translation (`offset_px = (offset_px + delta).clamp(0, max)`), immediately canceling any
//!   active discrete-wheel ease or rapid-flick acceleration so native OS/libinput inertia is
//!   never hijacked.
//! - **Touch / pointer drag (`on_drag_delta`)**: anchor-aware 1:1 finger drag where `+dy_px`
//!   means the finger moves downward (`Top` calls `on_pixel_delta(-dy_px)`, `Bottom` calls
//!   `on_pixel_delta(dy_px)`), decreasing [`ScrollState::view_top_px`] consistently in both
//!   modes.
//! - **Discrete mouse wheel (`on_line_delta`)**: crisp exponential ease-out (`40.0/s`, ~95–110ms
//!   settle) with an immediate Frame-1 opening advance from rest (zero ease-in or 1-frame latency on
//!   60–240 Hz displays) and mild rapid-flick acceleration (consecutive same-direction notches
//!   within `120ms` ramp smoothly up to `1.75x`, resetting immediately on pause or reversal).
//! - **Keyboard selection follow (`ensure_visible`)**: brings the selected content span `[y0, y1]`
//!   plus a subtle lookahead margin into view (either animated or immediate snap).
//! - **0 Hz idle (`step`)**: eases `offset_px -> target_px`, snaps within `snap_epsilon_px`
//!   (default `0.5px`), and returns `false` once settled so hosts render zero idle frames.

use std::time::{Duration, Instant};

use crate::draw::{clean_color, clip_to_bounds, safe_radius, UiDrawList, UiRect};
use crate::layout::clean_non_neg;
use crate::theme::ThemeTokens;

/// Pixel threshold below which `offset_px` snaps to `target_px` (0 Hz idle).
pub const SCROLL_SNAP_EPSILON_PX: f32 = 0.5;
/// Default discrete wheel step per line notch in logical pixels.
pub const DEFAULT_LINE_HEIGHT_PX: f32 = 34.0;
/// Exponential ease-out rate (1/s) for discrete wheel & keyboard scroll (~95–110ms crisp settle).
pub const DISCRETE_SCROLL_EASE_RATE: f32 = 40.0;
/// Maximum interval between same-direction discrete notches for rapid-flick acceleration.
pub const RAPID_FLICK_WINDOW: Duration = Duration::from_millis(120);
/// Maximum multiplier for consecutive rapid discrete wheel notches.
pub const RAPID_FLICK_MAX_MULT: f32 = 1.75;
/// Per-notch ramp increment for rapid discrete wheel flicks.
pub const RAPID_FLICK_STEP: f32 = 0.20;
/// Shared slim scrollbar thumb width in logical pixels across all Stage scrollable surfaces.
pub const SCROLLBAR_WIDTH_PX: f32 = 4.0;
/// Shared right-hand horizontal gutter reserved when a scrollable viewport overflows.
pub const SCROLLBAR_GUTTER_PX: f32 = 10.0;

/// Which end of the scrollable content corresponds to `offset_px == 0.0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScrollAnchor {
    /// `offset_px == 0.0` shows the top of the content (menus, lists, settings, viewers).
    #[default]
    Top,
    /// `offset_px == 0.0` shows the bottom of the content (chat streams, terminal scrollback).
    Bottom,
}

/// Tuning parameters for [`ScrollState`] discrete-wheel easing and rapid-flick acceleration.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScrollConfig {
    /// Discrete wheel step per line notch in logical pixels (default: [`DEFAULT_LINE_HEIGHT_PX`]).
    pub line_height_px: f32,
    /// Exponential ease-out rate in `1/s` (default: [`DISCRETE_SCROLL_EASE_RATE`]).
    pub ease_rate: f32,
    /// Pixel threshold below which `offset_px` snaps to `target_px`
    /// (default: [`SCROLL_SNAP_EPSILON_PX`]).
    pub snap_epsilon_px: f32,
    /// Maximum interval between same-direction discrete notches for rapid-flick acceleration
    /// (default: [`RAPID_FLICK_WINDOW`]).
    pub rapid_flick_window: Duration,
    /// Maximum multiplier for consecutive rapid discrete wheel notches
    /// (default: [`RAPID_FLICK_MAX_MULT`]).
    pub rapid_flick_max_mult: f32,
    /// Per-notch ramp increment for rapid discrete wheel flicks (default: [`RAPID_FLICK_STEP`]).
    pub rapid_flick_step: f32,
}

impl Default for ScrollConfig {
    fn default() -> Self {
        Self {
            line_height_px: DEFAULT_LINE_HEIGHT_PX,
            ease_rate: DISCRETE_SCROLL_EASE_RATE,
            snap_epsilon_px: SCROLL_SNAP_EPSILON_PX,
            rapid_flick_window: RAPID_FLICK_WINDOW,
            rapid_flick_max_mult: RAPID_FLICK_MAX_MULT,
            rapid_flick_step: RAPID_FLICK_STEP,
        }
    }
}

impl ScrollConfig {
    fn sanitized(self) -> Self {
        Self {
            line_height_px: if self.line_height_px.is_finite() && self.line_height_px > 0.0 {
                self.line_height_px
            } else {
                DEFAULT_LINE_HEIGHT_PX
            },
            ease_rate: if self.ease_rate.is_finite() && self.ease_rate > 0.0 {
                self.ease_rate
            } else {
                DISCRETE_SCROLL_EASE_RATE
            },
            snap_epsilon_px: if self.snap_epsilon_px.is_finite() && self.snap_epsilon_px > 0.0 {
                self.snap_epsilon_px
            } else {
                SCROLL_SNAP_EPSILON_PX
            },
            rapid_flick_window: self.rapid_flick_window,
            rapid_flick_max_mult: if self.rapid_flick_max_mult.is_finite()
                && self.rapid_flick_max_mult >= 1.0
            {
                self.rapid_flick_max_mult
            } else {
                RAPID_FLICK_MAX_MULT
            },
            rapid_flick_step: if self.rapid_flick_step.is_finite() && self.rapid_flick_step >= 0.0 {
                self.rapid_flick_step
            } else {
                RAPID_FLICK_STEP
            },
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum WheelClock {
    Instant(Instant),
    Millis(u64),
}

/// Reusable vertical pixel-scroll state for GPU-clipped HUD lists, documents, and streams.
#[derive(Clone, Debug)]
pub struct ScrollState {
    anchor: ScrollAnchor,
    config: ScrollConfig,
    offset_px: f32,
    target_px: f32,
    content_height: f32,
    viewport_height: f32,
    last_wheel_at: Option<WheelClock>,
    last_wheel_sign: i8,
    flick_mult: f32,
}

impl Default for ScrollState {
    fn default() -> Self {
        Self::new()
    }
}

impl ScrollState {
    /// Create a zeroed top-anchored scroll state using [`ScrollConfig::default`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_config_anchored(ScrollConfig::default(), ScrollAnchor::Top)
    }

    /// Create a zeroed scroll state with the given [`ScrollAnchor`] and [`ScrollConfig::default`].
    #[must_use]
    pub fn new_anchored(anchor: ScrollAnchor) -> Self {
        Self::with_config_anchored(ScrollConfig::default(), anchor)
    }

    /// Create a zeroed top-anchored scroll state with a custom per-line discrete wheel step
    /// (logical px).
    #[must_use]
    pub fn with_line_height(line_height_px: f32) -> Self {
        Self::with_config(ScrollConfig {
            line_height_px,
            ..ScrollConfig::default()
        })
    }

    /// Create a zeroed top-anchored scroll state with custom [`ScrollConfig`].
    #[must_use]
    pub fn with_config(cfg: ScrollConfig) -> Self {
        Self::with_config_anchored(cfg, ScrollAnchor::Top)
    }

    /// Create a zeroed scroll state with custom [`ScrollConfig`] and [`ScrollAnchor`].
    #[must_use]
    pub fn with_config_anchored(cfg: ScrollConfig, anchor: ScrollAnchor) -> Self {
        Self {
            anchor,
            config: cfg.sanitized(),
            offset_px: 0.0,
            target_px: 0.0,
            content_height: 0.0,
            viewport_height: 0.0,
            last_wheel_at: None,
            last_wheel_sign: 0,
            flick_mult: 1.0,
        }
    }

    /// Which end of the scrollable content represents `offset_px == 0.0`.
    #[must_use]
    pub fn anchor(&self) -> ScrollAnchor {
        self.anchor
    }

    /// Sanitized tuning configuration for this scroll state.
    #[must_use]
    pub fn config(&self) -> ScrollConfig {
        self.config
    }

    /// Update the discrete wheel step per line notch (e.g. after content font zoom).
    pub fn set_line_height(&mut self, line_height_px: f32) {
        if line_height_px.is_finite() && line_height_px > 0.0 {
            self.config.line_height_px = line_height_px;
        }
    }

    /// Current rendered vertical scroll offset from the anchor origin in logical pixels
    /// (`0.0..=max_scroll_px()`).
    #[must_use]
    pub fn offset_px(&self) -> f32 {
        self.offset_px
    }

    /// Current target vertical scroll offset from the anchor origin in logical pixels
    /// (`0.0..=max_scroll_px()`).
    #[must_use]
    pub fn target_px(&self) -> f32 {
        self.target_px
    }

    /// Last synced content height in logical pixels.
    #[must_use]
    pub fn content_height(&self) -> f32 {
        self.content_height
    }

    /// Last synced viewport height in logical pixels.
    #[must_use]
    pub fn viewport_height(&self) -> f32 {
        self.viewport_height
    }

    /// Maximum legal vertical scroll offset `(content_height - viewport_height).max(0.0)`.
    #[must_use]
    pub fn max_scroll_px(&self) -> f32 {
        (self.content_height - self.viewport_height).max(0.0)
    }

    /// Top of the visible viewport in content coordinates (`0.0` = top of content):
    /// - [`ScrollAnchor::Top`] — `offset_px()`
    /// - [`ScrollAnchor::Bottom`] — `(max_scroll_px() - offset_px()).max(0.0)`
    #[must_use]
    pub fn view_top_px(&self) -> f32 {
        match self.anchor {
            ScrollAnchor::Top => self.offset_px,
            ScrollAnchor::Bottom => (self.max_scroll_px() - self.offset_px).max(0.0),
        }
    }

    /// Compute the visible viewport top in content coordinates against *live* `content_h` and
    /// `viewport_h` (never lagging a frame behind [`Self::set_bounds`] under 0 Hz idle).
    #[must_use]
    pub fn live_view_top_px(&self, content_h: f32, viewport_h: f32) -> f32 {
        let max = (clean_non_neg(content_h) - clean_non_neg(viewport_h)).max(0.0);
        let off = self.offset_px.clamp(0.0, max);
        match self.anchor {
            ScrollAnchor::Top => off,
            ScrollAnchor::Bottom => (max - off).max(0.0),
        }
    }

    /// Whether the viewport is currently at (or within `0.5px` of) the bottom of the content.
    #[must_use]
    pub fn is_at_bottom(&self) -> bool {
        match self.anchor {
            ScrollAnchor::Bottom => self.offset_px <= 0.5,
            ScrollAnchor::Top => self.offset_px >= self.max_scroll_px() - 0.5,
        }
    }

    /// Whether an active ease animation is still settling toward `target_px`.
    #[must_use]
    pub fn is_animating(&self) -> bool {
        (self.target_px - self.offset_px).abs() > self.config.snap_epsilon_px
    }

    /// Reset scroll position to the anchor origin (`0.0`: top for [`ScrollAnchor::Top`], bottom
    /// for [`ScrollAnchor::Bottom`]) and clear any active ease or flick ramp.
    pub fn reset(&mut self) {
        self.offset_px = 0.0;
        self.target_px = 0.0;
        self.clear_flick();
    }

    /// Snap immediately to the bottom of the content and cancel active ease / flick ramp.
    pub fn scroll_to_bottom(&mut self) {
        let next = match self.anchor {
            ScrollAnchor::Bottom => 0.0,
            ScrollAnchor::Top => self.max_scroll_px(),
        };
        self.offset_px = next;
        self.target_px = next;
        self.clear_flick();
    }

    /// Snap immediately to the top of the content and cancel active ease / flick ramp.
    pub fn scroll_to_top(&mut self) {
        let next = match self.anchor {
            ScrollAnchor::Top => 0.0,
            ScrollAnchor::Bottom => self.max_scroll_px(),
        };
        self.offset_px = next;
        self.target_px = next;
        self.clear_flick();
    }

    /// Jump immediately to anchor-relative offset `px` (clamped to valid bounds) and cancel active
    /// ease / flick ramp.
    pub fn set_offset_px(&mut self, px: f32) -> bool {
        let clean = if px.is_finite() { px } else { 0.0 };
        let next = clean.clamp(0.0, self.max_scroll_px());
        let changed = (self.offset_px - next).abs() > 1e-4 || (self.target_px - next).abs() > 1e-4;
        self.offset_px = next;
        self.target_px = next;
        self.clear_flick();
        changed
    }

    /// Sync content and viewport heights, clamping `offset_px` and `target_px` into valid bounds.
    pub fn set_bounds(&mut self, content_height: f32, viewport_height: f32) {
        self.content_height = if content_height.is_finite() && content_height > 0.0 {
            content_height
        } else {
            0.0
        };
        self.viewport_height = if viewport_height.is_finite() && viewport_height > 0.0 {
            viewport_height
        } else {
            0.0
        };
        let max = self.max_scroll_px();
        self.offset_px = self.offset_px.clamp(0.0, max);
        self.target_px = self.target_px.clamp(0.0, max);
    }

    /// Snap any in-flight ease immediately to `target_px` (e.g. when animations are disabled).
    pub fn snap(&mut self) -> bool {
        let changed = (self.offset_px - self.target_px).abs() > 1e-4;
        self.offset_px = self.target_px.clamp(0.0, self.max_scroll_px());
        self.target_px = self.offset_px;
        changed
    }

    /// Apply a continuous trackpad / pixel scroll delta in anchor-relative logical pixels (`> 0`
    /// increases `offset_px`, `< 0` decreases `offset_px`). Always 1:1 direct zero-lag and cancels
    /// active discrete-wheel ease/flick.
    pub fn on_pixel_delta(&mut self, delta_y_px: f32) -> bool {
        if !delta_y_px.is_finite() || delta_y_px == 0.0 {
            return false;
        }
        let max = self.max_scroll_px();
        let next = (self.offset_px + delta_y_px).clamp(0.0, max);
        let changed = (self.offset_px - next).abs() > 1e-4 || (self.target_px - next).abs() > 1e-4;
        self.offset_px = next;
        self.target_px = next;
        self.clear_flick();
        changed
    }

    /// Apply a 1:1 finger / pointer drag delta where `+dy_px` means the finger moves DOWN:
    /// - [`ScrollAnchor::Top`] — calls `on_pixel_delta(-dy_px)`
    /// - [`ScrollAnchor::Bottom`] — calls `on_pixel_delta(dy_px)`
    ///
    /// In both anchor modes, dragging the finger downward moves content downward (decreasing
    /// [`Self::view_top_px`]).
    pub fn on_drag_delta(&mut self, dy_px: f32) -> bool {
        match self.anchor {
            ScrollAnchor::Top => self.on_pixel_delta(-dy_px),
            ScrollAnchor::Bottom => self.on_pixel_delta(dy_px),
        }
    }

    /// Apply a discrete mouse-wheel delta in lines (`> 0` increases `target_px`, `< 0` decreases
    /// `target_px`) with crisp exponential ease-out, immediate Frame-1 kick from rest, and gentle
    /// rapid-flick acceleration (up to `config.rapid_flick_max_mult`, resetting immediately on pause
    /// or direction reversal).
    pub fn on_line_delta(&mut self, lines_y: f32, now: Instant) -> bool {
        if !lines_y.is_finite() || lines_y == 0.0 {
            return false;
        }
        let sign: i8 = if lines_y > 0.0 { 1 } else { -1 };
        let consecutive_same_dir = self.last_wheel_sign == sign
            && matches!(
                self.last_wheel_at,
                Some(WheelClock::Instant(t))
                    if now.saturating_duration_since(t) <= self.config.rapid_flick_window
            );
        self.apply_line_delta(
            lines_y,
            sign,
            consecutive_same_dir,
            WheelClock::Instant(now),
        )
    }

    /// Deterministic millisecond-clock variant of [`Self::on_line_delta`] requiring no
    /// [`std::time::Instant`].
    ///
    /// `now_ms` is a host-supplied monotonic millisecond timestamp (live wall-clock ms or
    /// deterministic test-tape virtual ms).
    pub fn on_line_delta_ms(&mut self, lines_y: f32, now_ms: u64) -> bool {
        if !lines_y.is_finite() || lines_y == 0.0 {
            return false;
        }
        let sign: i8 = if lines_y > 0.0 { 1 } else { -1 };
        let window_ms =
            u64::try_from(self.config.rapid_flick_window.as_millis()).unwrap_or(u64::MAX);
        let consecutive_same_dir = self.last_wheel_sign == sign
            && matches!(
                self.last_wheel_at,
                Some(WheelClock::Millis(prev)) if now_ms >= prev && now_ms - prev <= window_ms
            );
        self.apply_line_delta(
            lines_y,
            sign,
            consecutive_same_dir,
            WheelClock::Millis(now_ms),
        )
    }

    fn apply_line_delta(
        &mut self,
        lines_y: f32,
        sign: i8,
        consecutive_same_dir: bool,
        clock: WheelClock,
    ) -> bool {
        let was_animating = self.is_animating();
        let reversed = if consecutive_same_dir {
            self.flick_mult = (self.flick_mult + self.config.rapid_flick_step)
                .min(self.config.rapid_flick_max_mult);
            false
        } else {
            let rev = self.last_wheel_sign != 0 && self.last_wheel_sign != sign;
            self.flick_mult = 1.0;
            if rev {
                // Reversing wheel direction cancels any remaining forward ease immediately.
                self.target_px = self.offset_px;
            }
            rev
        };
        self.last_wheel_sign = sign;
        self.last_wheel_at = Some(clock);

        let max = self.max_scroll_px();
        let delta_px = lines_y * self.config.line_height_px * self.flick_mult;
        let next_target = (self.target_px + delta_px).clamp(0.0, max);
        let changed = (self.target_px - next_target).abs() > 1e-4;
        self.target_px = next_target;
        if changed && (!was_animating || reversed) {
            self.kick_opening_step();
        }
        changed || self.is_animating()
    }

    /// Visual scrollbar thumb position along the track, always `0.0` at the visual top and `1.0`
    /// at the visual bottom:
    /// - [`ScrollAnchor::Top`] — `offset_px / max_scroll_px` (`0.0` when `max_scroll_px <= 0.0`)
    /// - [`ScrollAnchor::Bottom`] — `1.0 - offset_px / max_scroll_px` (`1.0` when
    ///   `max_scroll_px <= 0.0`)
    #[must_use]
    pub fn thumb_fraction(&self) -> f32 {
        let max = self.max_scroll_px();
        match self.anchor {
            ScrollAnchor::Top => {
                if max <= 0.0 {
                    0.0
                } else {
                    (self.offset_px / max).clamp(0.0, 1.0)
                }
            }
            ScrollAnchor::Bottom => {
                if max <= 0.0 {
                    1.0
                } else {
                    (1.0 - self.offset_px / max).clamp(0.0, 1.0)
                }
            }
        }
    }

    /// Jump immediately to the position corresponding to visual scrollbar thumb fraction `frac`
    /// (`0.0` = visual top, `1.0` = visual bottom), clamping `frac` to `0.0..=1.0` and canceling any
    /// active animation / flick ramp. Returns `true` if the offset or target changed.
    pub fn set_thumb_fraction(&mut self, frac: f32) -> bool {
        if !frac.is_finite() {
            return false;
        }
        let f = frac.clamp(0.0, 1.0);
        let max = self.max_scroll_px();
        let next = match self.anchor {
            ScrollAnchor::Top => f * max,
            ScrollAnchor::Bottom => (1.0 - f) * max,
        };
        let changed = (self.offset_px - next).abs() > 1e-4 || (self.target_px - next).abs() > 1e-4;
        self.offset_px = next;
        self.target_px = next;
        self.clear_flick();
        changed
    }

    /// Keep the currently viewed content locked on screen when `delta_h` pixels append at the
    /// bottom of a [`ScrollAnchor::Bottom`] view.
    ///
    /// - No-op for [`ScrollAnchor::Top`], non-positive/non-finite `delta_h`, or when pinned at the
    ///   bottom (`offset_px <= 0.5`).
    /// - Call [`Self::set_bounds`] with the updated content height *before* calling this method so
    ///   the clamp against [`Self::max_scroll_px`] includes the appended `delta_h`.
    pub fn adjust_on_content_append(&mut self, delta_h: f32) {
        if self.anchor != ScrollAnchor::Bottom
            || !delta_h.is_finite()
            || delta_h <= 0.0
            || self.offset_px <= 0.5
        {
            return;
        }
        let max = self.max_scroll_px();
        self.offset_px = (self.offset_px + delta_h).clamp(0.0, max);
        self.target_px = (self.target_px + delta_h).clamp(0.0, max);
    }

    /// Ensure content vertical span `[y0, y1]` (in content coordinates from top, plus a bounded
    /// `lookahead_px` breathing margin) stays visible inside the scroll viewport. Snaps
    /// immediately when `!animate`.
    pub fn ensure_visible(&mut self, y0: f32, y1: f32, lookahead_px: f32, animate: bool) -> bool {
        if !y0.is_finite() || !y1.is_finite() || self.viewport_height <= 0.0 {
            return false;
        }
        let top = y0.min(y1).max(0.0);
        let bottom = y0.max(y1).max(top);
        let item_h = bottom - top;
        let max_margin = ((self.viewport_height - item_h) * 0.5).max(0.0);
        let margin = if lookahead_px.is_finite() && lookahead_px > 0.0 {
            lookahead_px.min(max_margin)
        } else {
            0.0
        };
        let desired_top = (top - margin).max(0.0);
        let desired_bottom = bottom + margin;

        let max = self.max_scroll_px();
        let mut next_view_top = match self.anchor {
            ScrollAnchor::Top => self.target_px,
            ScrollAnchor::Bottom => (max - self.target_px).max(0.0),
        };
        if desired_top < next_view_top {
            next_view_top = desired_top;
        } else if desired_bottom > next_view_top + self.viewport_height {
            next_view_top = desired_bottom - self.viewport_height;
        }
        next_view_top = next_view_top.clamp(0.0, max);
        let next = match self.anchor {
            ScrollAnchor::Top => next_view_top,
            ScrollAnchor::Bottom => (max - next_view_top).clamp(0.0, max),
        };
        self.clear_flick();

        if !animate {
            let changed =
                (self.offset_px - next).abs() > 1e-4 || (self.target_px - next).abs() > 1e-4;
            self.offset_px = next;
            self.target_px = next;
            changed
        } else {
            let was_animating = self.is_animating();
            let changed = (self.target_px - next).abs() > 1e-4;
            self.target_px = next;
            if changed && !was_animating {
                self.kick_opening_step();
            }
            changed || self.is_animating()
        }
    }

    /// Advance exponential ease-out by `dt_secs`, returning `(moved, still_animating)`.
    ///
    /// `moved` is `true` even on the final settling frame that snaps `offset_px` to `target_px`
    /// so callers always paint the settled pixel position before going 0 Hz idle.
    pub fn step_with_change(&mut self, dt_secs: f32) -> (bool, bool) {
        let max = self.max_scroll_px();
        let before = self.offset_px;
        self.offset_px = self.offset_px.clamp(0.0, max);
        self.target_px = self.target_px.clamp(0.0, max);

        let diff = self.target_px - self.offset_px;
        let eps = self.config.snap_epsilon_px;
        if !diff.is_finite() || diff.abs() <= eps {
            self.offset_px = self.target_px;
            return ((self.offset_px - before).abs() > 1e-4, false);
        }
        let dt = if dt_secs.is_finite() {
            dt_secs.clamp(0.0, 0.1)
        } else {
            0.0
        };
        let alpha = 1.0 - (-self.config.ease_rate * dt).exp();
        let prev = self.offset_px;
        let next = (prev + diff * alpha).clamp(0.0, max);
        if (alpha > 0.0 && next == prev) || (self.target_px - next).abs() <= eps {
            self.offset_px = self.target_px;
            ((self.offset_px - before).abs() > 1e-4, false)
        } else {
            self.offset_px = next;
            ((self.offset_px - before).abs() > 1e-4, true)
        }
    }

    /// Advance exponential ease-out by `dt_secs`. Snaps within `config.snap_epsilon_px` (default
    /// [`SCROLL_SNAP_EPSILON_PX`]) and returns `false` when fully settled (0 Hz idle).
    pub fn step(&mut self, dt_secs: f32) -> bool {
        self.step_with_change(dt_secs).1
    }

    /// Advance `offset_px` by one crisp opening fraction (~36% at `40/s`) when starting a discrete
    /// impulse from rest so Frame 1 is always the largest step across 60–240 Hz displays (zero
    /// ease-in and zero dead latency frame).
    fn kick_opening_step(&mut self) {
        let max = self.max_scroll_px();
        let diff = self.target_px - self.offset_px;
        let eps = self.config.snap_epsilon_px;
        if !diff.is_finite() || diff.abs() <= eps {
            self.offset_px = self.target_px;
            return;
        }
        let alpha = 1.0 - (-self.config.ease_rate / 90.0).exp();
        let next = (self.offset_px + diff * alpha).clamp(0.0, max);
        if (self.target_px - next).abs() <= eps {
            self.offset_px = self.target_px;
        } else {
            self.offset_px = next;
        }
    }

    fn clear_flick(&mut self) {
        self.last_wheel_at = None;
        self.last_wheel_sign = 0;
        self.flick_mult = 1.0;
    }
}

/// Tuning parameters for computing scrollbar track and thumb geometry ([`ScrollbarGeom`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollbarMetrics {
    /// Vertical padding inset from the viewport top and bottom edges.
    pub pad_y: f32,
    /// Minimum track height (px) when viewport is very short.
    pub min_track_h: f32,
    /// Minimum thumb height (px) for legibility/touchability.
    pub min_thumb_h: f32,
}

impl ScrollbarMetrics {
    /// Slim Stage desktop scrollbar metrics.
    pub const STAGE: Self = Self {
        pad_y: 4.0,
        min_track_h: 8.0,
        min_thumb_h: 20.0,
    };

    /// Wider touch-friendly scrollbar metrics (e.g. E-Ink / tablet scrub rail).
    pub const TOUCH: Self = Self {
        pad_y: 14.0,
        min_track_h: 40.0,
        min_thumb_h: 56.0,
    };
}

/// Shared vertical track & thumb geometry for a scrollable viewport, usable by both desktop HUD
/// scrollbars ([`paint_scrollbar`]) and touch-scrubbed scroll rails.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollbarGeom {
    pub track_y: f32,
    pub track_h: f32,
    pub thumb_y: f32,
    pub thumb_h: f32,
}

impl ScrollbarGeom {
    /// Compute scrollbar track and thumb geometry relative to `origin_y` for top-referenced
    /// `view_top` (`0.0..=max_scroll`). Returns `None` when content fits inside `viewport_h`.
    #[must_use]
    pub fn compute(
        origin_y: f32,
        viewport_h: f32,
        content_h: f32,
        view_top: f32,
        metrics: ScrollbarMetrics,
    ) -> Option<Self> {
        if !origin_y.is_finite()
            || !viewport_h.is_finite()
            || !content_h.is_finite()
            || viewport_h <= 0.0
            || content_h <= 0.0
        {
            return None;
        }
        let max_s = (content_h - viewport_h).max(0.0);
        if max_s <= 0.5 {
            return None;
        }
        let pad_y = if metrics.pad_y.is_finite() {
            metrics.pad_y.max(0.0)
        } else {
            0.0
        };
        let min_track = if metrics.min_track_h.is_finite() {
            metrics.min_track_h.max(1.0)
        } else {
            1.0
        };
        let min_thumb = if metrics.min_thumb_h.is_finite() {
            metrics.min_thumb_h.max(1.0)
        } else {
            1.0
        };
        let track_y = origin_y + pad_y;
        let track_h = (viewport_h - pad_y * 2.0).max(min_track);
        let thumb_h = ((viewport_h / content_h.max(viewport_h)) * track_h)
            .clamp(min_thumb.min(track_h), track_h);
        let clean_top = if view_top.is_finite() {
            view_top.clamp(0.0, max_s)
        } else {
            0.0
        };
        let frac = (clean_top / max_s).clamp(0.0, 1.0);
        let thumb_y = track_y + frac * (track_h - thumb_h);
        Some(Self {
            track_y,
            track_h,
            thumb_y,
            thumb_h,
        })
    }

    /// Compute scrollbar track and thumb geometry from a [`ScrollState`] (supports both
    /// [`ScrollAnchor::Top`] and [`ScrollAnchor::Bottom`]). Returns `None` when content fits.
    #[must_use]
    pub fn compute_for_scroll(
        origin_y: f32,
        scroll: &ScrollState,
        metrics: ScrollbarMetrics,
    ) -> Option<Self> {
        let max_s = scroll.max_scroll_px();
        if max_s <= 0.5 {
            return None;
        }
        Self::compute(
            origin_y,
            scroll.viewport_height(),
            scroll.content_height(),
            scroll.thumb_fraction() * max_s,
            metrics,
        )
    }

    /// Map a pointer/touch `screen_y` along the track to a normalized visual thumb fraction
    /// (`0.0` = visual top, `1.0` = visual bottom) for [`ScrollState::set_thumb_fraction`].
    #[must_use]
    pub fn y_to_thumb_fraction(
        screen_y: f32,
        origin_y: f32,
        viewport_h: f32,
        content_h: f32,
        metrics: ScrollbarMetrics,
    ) -> Option<f32> {
        if !screen_y.is_finite() {
            return None;
        }
        let g = Self::compute(origin_y, viewport_h, content_h, 0.0, metrics)?;
        let travel = (g.track_h - g.thumb_h).max(1.0);
        let frac = ((screen_y - (g.track_y + g.thumb_h * 0.5)) / travel).clamp(0.0, 1.0);
        Some(frac)
    }
}

/// Paint Stage's shared slim rounded scrollbar thumb along the right edge of `viewport` whenever
/// `content_height > viewport[3] + 0.5`. Returns `true` when a thumb was emitted.
pub fn paint_scrollbar(
    dl: &mut UiDrawList,
    viewport: [f32; 4],
    content_height: f32,
    offset_px: f32,
    bounds: (f32, f32),
    theme: &ThemeTokens,
    z: f32,
) -> bool {
    if !viewport[2].is_finite()
        || !viewport[3].is_finite()
        || viewport[2] <= SCROLLBAR_WIDTH_PX + 4.0
        || viewport[3] < 12.0
    {
        return false;
    }
    let metrics = ScrollbarMetrics {
        pad_y: ScrollbarMetrics::STAGE.pad_y.min(viewport[3] * 0.15),
        ..ScrollbarMetrics::STAGE
    };
    let Some(g) =
        ScrollbarGeom::compute(viewport[1], viewport[3], content_height, offset_px, metrics)
    else {
        return false;
    };
    let thumb_x = viewport[0] + viewport[2] - SCROLLBAR_WIDTH_PX - 2.0;
    let Some(thumb) = clip_to_bounds([thumb_x, g.thumb_y, SCROLLBAR_WIDTH_PX, g.thumb_h], bounds)
    else {
        return false;
    };
    dl.rects.push(UiRect {
        rect: thumb,
        fill: clean_color(theme.text_muted.with_alpha(0.42).0),
        border: [0.0; 4],
        border_width: 0.0,
        radius: safe_radius(SCROLLBAR_WIDTH_PX * 0.5, thumb),
        corners: 0,
        z,
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixel_delta_is_exact_1_to_1_zero_lag_and_cancels_wheel_ease() {
        let mut s = ScrollState::new();
        s.set_bounds(1200.0, 400.0);
        let t0 = Instant::now();

        // Start a discrete wheel ease first: Frame 1 immediately advances from rest (zero ease-in).
        assert!(s.on_line_delta(2.0, t0));
        assert!(s.is_animating());
        let after_kick = s.offset_px();
        assert!(
            after_kick > 0.0 && after_kick < 2.0 * DEFAULT_LINE_HEIGHT_PX,
            "expected immediate Frame-1 advance from rest, got {after_kick}"
        );
        assert!((s.target_px() - 2.0 * DEFAULT_LINE_HEIGHT_PX).abs() < 1e-3);

        // Continuous trackpad pixel scroll jumps 1:1 from current offset_px and cancels the ease.
        assert!(s.on_pixel_delta(37.5));
        assert!((s.offset_px() - (after_kick + 37.5)).abs() < 1e-3);
        assert!((s.target_px() - (after_kick + 37.5)).abs() < 1e-3);
        assert!(!s.is_animating());
        assert!(!s.step(0.016));

        // Clamps cleanly at both 0.0 and max_scroll_px (800.0).
        assert!(s.on_pixel_delta(5000.0));
        assert!((s.offset_px() - 800.0).abs() < 1e-4);
        assert!(!s.on_pixel_delta(10.0));
        assert!(s.on_pixel_delta(-9999.0));
        assert_eq!(s.offset_px(), 0.0);
    }

    #[test]
    fn line_delta_accelerates_rapid_flicks_resets_on_pause_and_cancels_on_reversal() {
        let mut s = ScrollState::with_line_height(30.0);
        s.set_bounds(2000.0, 400.0);
        let t0 = Instant::now();

        // Notch 1: 1.0x = 30px
        s.on_line_delta(1.0, t0);
        assert!((s.target_px() - 30.0).abs() < 1e-3);

        // Rapid notches within 120ms ramp up toward 1.75x.
        let t1 = t0 + Duration::from_millis(40);
        s.on_line_delta(1.0, t1);
        let step2 = s.target_px() - 30.0;
        assert!(
            step2 > 30.0 && step2 < 30.0 * RAPID_FLICK_MAX_MULT,
            "expected ramped step > 30px, got {step2}"
        );

        let mut now = t1;
        for _ in 0..8 {
            now += Duration::from_millis(30);
            let prev = s.target_px();
            s.on_line_delta(1.0, now);
            let delta = s.target_px() - prev;
            assert!(
                delta <= 30.0 * RAPID_FLICK_MAX_MULT + 1e-3,
                "accel must cap at 1.75x, got {delta}"
            );
        }

        // Direction reversal cancels forward ease immediately and resets multiplier to 1.0x.
        s.step(0.016);
        let cur_offset = s.offset_px();
        assert!(s.target_px() > cur_offset);
        now += Duration::from_millis(20);
        s.on_line_delta(-1.0, now);
        assert!(
            (s.target_px() - (cur_offset - 30.0).max(0.0)).abs() < 1e-3,
            "direction reversal must cancel forward ease and use 1.0x step"
        );

        // Pause longer than 120ms resets acceleration back to 1.0x.
        s.snap();
        let after_pause = now + Duration::from_millis(300);
        let before = s.target_px();
        s.on_line_delta(1.0, after_pause);
        assert!((s.target_px() - (before + 30.0)).abs() < 1e-3);
    }

    #[test]
    fn ensure_visible_respects_lookahead_and_step_settles_to_zero_hz_idle() {
        let mut s = ScrollState::new();
        s.set_bounds(1000.0, 300.0);

        // Item well below viewport: animates target to keep 20px lookahead below y1=480.
        assert!(s.ensure_visible(448.0, 480.0, 20.0, true));
        assert!((s.target_px() - 200.0).abs() < 1e-3);
        assert!(s.is_animating());

        // Step frames until settled; settles well within 0.5s and then reports 0 Hz idle.
        let mut frames = 0;
        while s.step(1.0 / 60.0) {
            frames += 1;
            assert!(frames < 60, "scroll ease should settle quickly");
        }
        assert!((s.offset_px() - 200.0).abs() < 1e-4);
        assert!(!s.is_animating());
        assert!(!s.step(1.0 / 60.0));

        // Immediate (non-animated) ensure_visible snaps offset & target together.
        assert!(s.ensure_visible(10.0, 42.0, 16.0, false));
        assert_eq!(s.offset_px(), 0.0);
        assert_eq!(s.target_px(), 0.0);

        // Shrinking content clamps existing offset cleanly.
        s.set_offset_px(500.0);
        assert!((s.offset_px() - 500.0).abs() < 1e-4);
        s.set_bounds(420.0, 300.0);
        assert!((s.offset_px() - 120.0).abs() < 1e-4);
        assert!((s.target_px() - 120.0).abs() < 1e-4);
    }

    #[test]
    fn top_anchor_view_top_drag_thumb_and_endpoints() {
        let mut s = ScrollState::new();
        assert_eq!(s.anchor(), ScrollAnchor::Top);
        // Empty/non-scrollable bounds: thumb sits at visual top (0.0), bottom check is true.
        s.set_bounds(200.0, 400.0);
        assert_eq!(s.max_scroll_px(), 0.0);
        assert_eq!(s.view_top_px(), 0.0);
        assert_eq!(s.thumb_fraction(), 0.0);
        assert!(s.is_at_bottom());

        // Scrollable bounds: max_scroll = 800.
        s.set_bounds(1200.0, 400.0);
        assert_eq!(s.content_height(), 1200.0);
        assert_eq!(s.viewport_height(), 400.0);
        assert_eq!(s.max_scroll_px(), 800.0);
        assert_eq!(s.view_top_px(), 0.0);
        assert!(!s.is_at_bottom());

        // Finger drags UP (-120px) -> content moves up -> view_top increases by 120.
        assert!(s.on_drag_delta(-120.0));
        assert!((s.offset_px() - 120.0).abs() < 1e-4);
        assert!((s.view_top_px() - 120.0).abs() < 1e-4);
        assert!((s.thumb_fraction() - 0.15).abs() < 1e-4);

        // Finger drags DOWN (+40px) -> content moves down -> view_top decreases by 40.
        assert!(s.on_drag_delta(40.0));
        assert!((s.offset_px() - 80.0).abs() < 1e-4);
        assert!((s.view_top_px() - 80.0).abs() < 1e-4);

        // Thumb drag to visual bottom / middle / top (with out-of-range clamping).
        assert!(s.set_thumb_fraction(0.5));
        assert!((s.offset_px() - 400.0).abs() < 1e-4);
        assert!((s.thumb_fraction() - 0.5).abs() < 1e-4);
        assert!(!s.is_at_bottom());

        assert!(s.set_thumb_fraction(1.5));
        assert!((s.offset_px() - 800.0).abs() < 1e-4);
        assert!((s.thumb_fraction() - 1.0).abs() < 1e-4);
        assert!(s.is_at_bottom());
        assert!(!s.set_thumb_fraction(f32::NAN));

        // Explicit scroll_to_top / scroll_to_bottom / reset.
        s.scroll_to_top();
        assert_eq!(s.offset_px(), 0.0);
        assert_eq!(s.view_top_px(), 0.0);
        assert!(!s.is_at_bottom());

        s.scroll_to_bottom();
        assert!((s.offset_px() - 800.0).abs() < 1e-4);
        assert!((s.view_top_px() - 800.0).abs() < 1e-4);
        assert!(s.is_at_bottom());

        s.reset();
        assert_eq!(s.offset_px(), 0.0);
        assert_eq!(s.target_px(), 0.0);
    }

    #[test]
    fn bottom_anchor_view_top_drag_thumb_and_endpoints() {
        let mut s = ScrollState::new_anchored(ScrollAnchor::Bottom);
        assert_eq!(s.anchor(), ScrollAnchor::Bottom);

        // Non-scrollable bounds: pinned at bottom -> thumb sits at visual bottom (1.0).
        s.set_bounds(200.0, 400.0);
        assert_eq!(s.max_scroll_px(), 0.0);
        assert_eq!(s.view_top_px(), 0.0);
        assert_eq!(s.thumb_fraction(), 1.0);
        assert!(s.is_at_bottom());

        // Scrollable bounds: content=1200, viewport=400, max=800.
        // At anchor origin (offset=0), viewport shows 800..1200 (visual bottom).
        s.set_bounds(1200.0, 400.0);
        assert_eq!(s.offset_px(), 0.0);
        assert!((s.view_top_px() - 800.0).abs() < 1e-4);
        assert!((s.thumb_fraction() - 1.0).abs() < 1e-4);
        assert!(s.is_at_bottom());

        // Finger drags DOWN (+200px) -> pulls older history down -> view_top decreases by 200.
        assert!(s.on_drag_delta(200.0));
        assert!((s.offset_px() - 200.0).abs() < 1e-4);
        assert!((s.view_top_px() - 600.0).abs() < 1e-4);
        assert!((s.thumb_fraction() - 0.75).abs() < 1e-4);
        assert!(!s.is_at_bottom());

        // Finger drags UP (-50px) -> moves closer to live bottom -> view_top increases by 50.
        assert!(s.on_drag_delta(-50.0));
        assert!((s.offset_px() - 150.0).abs() < 1e-4);
        assert!((s.view_top_px() - 650.0).abs() < 1e-4);

        // Thumb fraction 0.0 = visual top (offset = max, view_top = 0).
        assert!(s.set_thumb_fraction(0.0));
        assert!((s.offset_px() - 800.0).abs() < 1e-4);
        assert_eq!(s.view_top_px(), 0.0);
        assert_eq!(s.thumb_fraction(), 0.0);
        assert!(!s.is_at_bottom());

        // Thumb fraction 0.25 = 25% from visual top (view_top = 200, offset = 600).
        assert!(s.set_thumb_fraction(0.25));
        assert!((s.offset_px() - 600.0).abs() < 1e-4);
        assert!((s.view_top_px() - 200.0).abs() < 1e-4);
        assert!((s.thumb_fraction() - 0.25).abs() < 1e-4);

        // Thumb fraction 1.0 = visual bottom (offset = 0).
        assert!(s.set_thumb_fraction(1.0));
        assert_eq!(s.offset_px(), 0.0);
        assert!((s.view_top_px() - 800.0).abs() < 1e-4);
        assert!(s.is_at_bottom());

        // scroll_to_top / scroll_to_bottom / reset.
        s.scroll_to_top();
        assert!((s.offset_px() - 800.0).abs() < 1e-4);
        assert_eq!(s.view_top_px(), 0.0);
        assert!(!s.is_at_bottom());

        s.scroll_to_bottom();
        assert_eq!(s.offset_px(), 0.0);
        assert!(s.is_at_bottom());

        s.scroll_to_top();
        s.reset();
        assert_eq!(s.offset_px(), 0.0);
        assert_eq!(s.target_px(), 0.0);
        assert!(s.is_at_bottom());
    }

    #[test]
    fn adjust_on_content_append_locks_scrolled_bottom_view_and_ignores_pinned_or_top() {
        // Bottom-anchored: pinned at bottom stays pinned when content grows.
        let mut pinned = ScrollState::new_anchored(ScrollAnchor::Bottom);
        pinned.set_bounds(1000.0, 400.0);
        assert!(pinned.is_at_bottom());
        pinned.set_bounds(1150.0, 400.0);
        pinned.adjust_on_content_append(150.0);
        assert_eq!(pinned.offset_px(), 0.0);
        assert!(pinned.is_at_bottom());

        // Bottom-anchored: scrolled away from bottom locks exact view_top_px on append.
        let mut s = ScrollState::new_anchored(ScrollAnchor::Bottom);
        s.set_bounds(1000.0, 400.0); // max = 600
        s.set_offset_px(250.0); // view_top = 350
        assert!((s.view_top_px() - 350.0).abs() < 1e-4);

        // Append 120px at bottom: set_bounds first, then adjust_on_content_append.
        s.set_bounds(1120.0, 400.0); // max = 720
        s.adjust_on_content_append(120.0);
        assert!((s.offset_px() - 370.0).abs() < 1e-4);
        assert!((s.target_px() - 370.0).abs() < 1e-4);
        assert!((s.view_top_px() - 350.0).abs() < 1e-4);

        // Even when scrolled all the way to the visual top (view_top == 0), append locks view_top == 0.
        s.scroll_to_top();
        assert_eq!(s.view_top_px(), 0.0);
        s.set_bounds(1200.0, 400.0); // max = 800
        s.adjust_on_content_append(80.0);
        assert!((s.offset_px() - 800.0).abs() < 1e-4);
        assert_eq!(s.view_top_px(), 0.0);

        // Non-positive / non-finite deltas are no-ops; oversized delta clamps to max_scroll_px.
        s.adjust_on_content_append(0.0);
        s.adjust_on_content_append(-20.0);
        s.adjust_on_content_append(f32::NAN);
        assert!((s.offset_px() - 800.0).abs() < 1e-4);
        s.set_offset_px(300.0);
        s.adjust_on_content_append(9999.0);
        assert!((s.offset_px() - 800.0).abs() < 1e-4);

        // Top-anchored view: adjust_on_content_append is always a no-op.
        let mut top = ScrollState::new();
        top.set_bounds(1000.0, 400.0);
        top.set_offset_px(250.0);
        top.set_bounds(1200.0, 400.0);
        top.adjust_on_content_append(200.0);
        assert!((top.offset_px() - 250.0).abs() < 1e-4);
    }

    #[test]
    fn bottom_anchor_ensure_visible_and_custom_config_sanitization() {
        let cfg = ScrollConfig {
            line_height_px: 40.0,
            ease_rate: 30.0,
            snap_epsilon_px: 0.5,
            rapid_flick_window: Duration::from_millis(120),
            rapid_flick_max_mult: 2.0,
            rapid_flick_step: 0.5,
        };
        let mut s = ScrollState::with_config_anchored(cfg, ScrollAnchor::Bottom);
        assert_eq!(s.config(), cfg);
        assert_eq!(s.anchor(), ScrollAnchor::Bottom);
        s.set_bounds(1000.0, 300.0); // max = 700, initially view_top = 700 (700..1000)

        // Ensure content span [100, 140] with 20px lookahead is visible -> view_top = 80, offset = 620.
        assert!(s.ensure_visible(100.0, 140.0, 20.0, false));
        assert!((s.view_top_px() - 80.0).abs() < 1e-4);
        assert!((s.offset_px() - 620.0).abs() < 1e-4);

        // Ensure content span [900, 950] with 20px lookahead is visible -> view_top = 670, offset = 30.
        assert!(s.ensure_visible(900.0, 950.0, 20.0, false));
        assert!((s.view_top_px() - 670.0).abs() < 1e-4);
        assert!((s.offset_px() - 30.0).abs() < 1e-4);

        // Invalid config values fall back to sane defaults.
        let bad = ScrollConfig {
            line_height_px: -5.0,
            ease_rate: f32::NAN,
            snap_epsilon_px: 0.0,
            rapid_flick_window: Duration::from_millis(100),
            rapid_flick_max_mult: 0.5,
            rapid_flick_step: -1.0,
        };
        let sanitized = ScrollState::with_config(bad).config();
        assert_eq!(sanitized.line_height_px, DEFAULT_LINE_HEIGHT_PX);
        assert_eq!(sanitized.ease_rate, DISCRETE_SCROLL_EASE_RATE);
        assert_eq!(sanitized.snap_epsilon_px, SCROLL_SNAP_EPSILON_PX);
        assert_eq!(sanitized.rapid_flick_max_mult, RAPID_FLICK_MAX_MULT);
        assert_eq!(sanitized.rapid_flick_step, RAPID_FLICK_STEP);
    }

    #[test]
    fn set_bounds_clamps_both_anchors_and_cancels_out_of_range_targets() {
        let mut b = ScrollState::new_anchored(ScrollAnchor::Bottom);
        b.set_bounds(1500.0, 500.0); // max = 1000
        b.set_offset_px(900.0);
        b.set_bounds(700.0, 500.0); // max = 200
        assert!((b.offset_px() - 200.0).abs() < 1e-4);
        assert!((b.target_px() - 200.0).abs() < 1e-4);
        assert_eq!(b.view_top_px(), 0.0);

        // Non-finite / negative bounds clamp safely to 0.
        b.set_bounds(f32::NAN, -10.0);
        assert_eq!(b.content_height(), 0.0);
        assert_eq!(b.viewport_height(), 0.0);
        assert_eq!(b.max_scroll_px(), 0.0);
        assert_eq!(b.offset_px(), 0.0);
        assert_eq!(b.target_px(), 0.0);
    }

    #[test]
    fn discrete_wheel_has_monotonic_deceleration_zero_ease_in_and_crisp_settle() {
        for hz in [60.0_f32, 120.0_f32, 240.0_f32] {
            let dt = 1.0 / hz;
            // Verify both nominal cadence and a 2ms post-hover opening tick remain strictly
            // decelerating (no ease-in) and settle crisply within 140ms.
            for first_tick_dt in [dt, 0.002_f32] {
                let mut s = ScrollState::new();
                s.set_bounds(2000.0, 400.0);
                let t0 = Instant::now();

                assert!(s.on_line_delta(1.0, t0));
                let kick = s.offset_px();
                assert!(kick > 0.0, "{hz}Hz: frame 1 must move immediately");

                // First frame includes the immediate opening kick + first tick step.
                let (m0, a0) = s.step_with_change(first_tick_dt);
                assert!(
                    m0 && a0,
                    "{hz}Hz (first_dt={first_tick_dt}): should ease smoothly"
                );
                let mut prev_step = s.offset_px();
                let mut elapsed = first_tick_dt;
                let settled_changed;
                loop {
                    let before = s.offset_px();
                    let (moved, animating) = s.step_with_change(dt);
                    let delta = s.offset_px() - before;
                    elapsed += dt;
                    if animating {
                        assert!(moved);
                        assert!(
                            delta <= prev_step + 1e-3,
                            "{hz}Hz (first_dt={first_tick_dt}) ease-in detected: step {delta} > prev {prev_step}"
                        );
                        prev_step = delta;
                    } else {
                        settled_changed = moved;
                        break;
                    }
                    assert!(elapsed < 0.25, "{hz}Hz settle took too long ({elapsed}s)");
                }
                assert!(
                    settled_changed,
                    "{hz}Hz: final snapping step must report moved=true for final frame paint"
                );
                assert!(
                    (s.offset_px() - DEFAULT_LINE_HEIGHT_PX).abs() < 1e-4,
                    "{hz}Hz must settle cleanly on target"
                );
                assert!(
                    elapsed <= 0.14,
                    "{hz}Hz crisp glide should settle within 140ms, took {elapsed:.3}s"
                );
                assert_eq!(s.step_with_change(dt), (false, false));
            }
        }
    }

    #[test]
    fn paint_scrollbar_only_emits_on_overflow_and_validates() {
        let theme = ThemeTokens::dark();
        let mut dl = UiDrawList::new(400.0, 300.0);
        // No overflow -> nothing drawn.
        assert!(!paint_scrollbar(
            &mut dl,
            [10.0, 10.0, 380.0, 280.0],
            200.0,
            0.0,
            (400.0, 300.0),
            &theme,
            0.25,
        ));
        assert!(dl.rects.is_empty());

        // Overflow -> slim 4px thumb positioned at top then bottom.
        assert!(paint_scrollbar(
            &mut dl,
            [10.0, 10.0, 380.0, 200.0],
            800.0,
            0.0,
            (400.0, 300.0),
            &theme,
            0.25,
        ));
        assert!(paint_scrollbar(
            &mut dl,
            [10.0, 10.0, 380.0, 200.0],
            800.0,
            600.0,
            (400.0, 300.0),
            &theme,
            0.25,
        ));
        assert_eq!(dl.rects.len(), 2);
        assert!((dl.rects[0].rect[2] - SCROLLBAR_WIDTH_PX).abs() < 1e-4);
        assert!(dl.rects[1].rect[1] > dl.rects[0].rect[1]);
        crate::validate_draw_list(&dl).expect("scrollbar draw list valid");
    }

    #[test]
    fn scrollbar_geom_returns_none_when_content_fits_or_non_finite() {
        assert_eq!(
            ScrollbarGeom::compute(0.0, 400.0, 400.0, 0.0, ScrollbarMetrics::TOUCH),
            None
        );
        assert_eq!(
            ScrollbarGeom::compute(0.0, 400.0, f32::NAN, 0.0, ScrollbarMetrics::STAGE),
            None
        );
        assert_eq!(
            ScrollbarGeom::y_to_thumb_fraction(
                f32::NAN,
                0.0,
                400.0,
                1200.0,
                ScrollbarMetrics::TOUCH
            ),
            None
        );
    }

    #[test]
    fn scrollbar_geom_unifies_top_and_bottom_scroll_states_and_scrub_fraction() {
        let origin_y = 240.0;
        let viewport_h = 1360.0;
        let content_h = 4000.0;
        let m = ScrollbarMetrics::TOUCH;
        let g0 = ScrollbarGeom::compute(origin_y, viewport_h, content_h, 0.0, m).unwrap();

        let mut top = ScrollState::new_anchored(ScrollAnchor::Top);
        top.set_bounds(content_h, viewport_h);
        let mut bot = ScrollState::new_anchored(ScrollAnchor::Bottom);
        bot.set_bounds(content_h, viewport_h);

        let y_mid = g0.track_y + g0.thumb_h * 0.5 + 150.0;
        let f_mid =
            ScrollbarGeom::y_to_thumb_fraction(y_mid, origin_y, viewport_h, content_h, m).unwrap();
        top.set_thumb_fraction(f_mid);
        bot.set_thumb_fraction(f_mid);

        let gt = ScrollbarGeom::compute_for_scroll(origin_y, &top, m).unwrap();
        let gb = ScrollbarGeom::compute_for_scroll(origin_y, &bot, m).unwrap();
        assert!((gt.thumb_y + gt.thumb_h * 0.5 - y_mid).abs() < 1e-2);
        assert!((gb.thumb_y + gb.thumb_h * 0.5 - y_mid).abs() < 1e-2);
    }

    #[test]
    fn scrollbar_geom_clamps_thumb_to_track_bounds() {
        let g = ScrollbarGeom::compute(10.0, 100.0, 100_000.0, 50_000.0, ScrollbarMetrics::STAGE)
            .unwrap();
        assert!(g.thumb_h >= ScrollbarMetrics::STAGE.min_thumb_h - 1e-4);
        assert!(g.thumb_y >= g.track_y);
        assert!(g.thumb_y + g.thumb_h <= g.track_y + g.track_h + 1e-4);
    }

    #[test]
    fn live_view_top_px_avoids_first_frame_bottom_anchor_lag() {
        // Brand-new bottom-anchored ScrollState before `set_bounds` ever ran (`content_height == 0`):
        // legacy `view_top_px()` returns 0.0, while `live_view_top_px(1200, 400)` returns 800.0!
        let mut bot = ScrollState::new_anchored(ScrollAnchor::Bottom);
        assert_eq!(bot.view_top_px(), 0.0);
        assert!((bot.live_view_top_px(1200.0, 400.0) - 800.0).abs() < 1e-4);

        // Once scrolled up by 150px, live_view_top_px reacts immediately if content grows to 1500px.
        bot.set_bounds(1200.0, 400.0);
        bot.set_offset_px(150.0);
        assert!((bot.live_view_top_px(1500.0, 400.0) - 950.0).abs() < 1e-4);
        // If content shrinks smaller than viewport, clamps cleanly to 0.0.
        assert_eq!(bot.live_view_top_px(200.0, 400.0), 0.0);
        assert_eq!(bot.live_view_top_px(f32::NAN, -10.0), 0.0);

        // Top-anchored clamps offset against live max.
        let mut top = ScrollState::new();
        top.set_bounds(1200.0, 400.0);
        top.set_offset_px(500.0);
        assert!((top.live_view_top_px(1200.0, 400.0) - 500.0).abs() < 1e-4);
        assert!((top.live_view_top_px(600.0, 400.0) - 200.0).abs() < 1e-4);
    }

    #[test]
    fn on_line_delta_ms_accelerates_resets_reverses_and_guards_non_monotonic_clock() {
        let mut s = ScrollState::with_line_height(30.0);
        s.set_bounds(2000.0, 400.0);

        // Notch 1 at t=1000ms -> 1.0x = 30px
        assert!(s.on_line_delta_ms(1.0, 1_000));
        assert!((s.target_px() - 30.0).abs() < 1e-3);

        // Rapid notch at t=1040ms (within 120ms) -> ramped > 30px
        assert!(s.on_line_delta_ms(1.0, 1_040));
        let step2 = s.target_px() - 30.0;
        assert!(step2 > 30.0 && step2 < 30.0 * RAPID_FLICK_MAX_MULT);

        // Non-monotonic timestamp (< prev) must NOT falsely accelerate; resets to 1.0x.
        let prev = s.target_px();
        assert!(s.on_line_delta_ms(1.0, 500));
        assert!((s.target_px() - (prev + 30.0)).abs() < 1e-3);

        // Many rapid notches cap at RAPID_FLICK_MAX_MULT.
        let mut t = 500;
        for _ in 0..8 {
            t += 30;
            let before = s.target_px();
            s.on_line_delta_ms(1.0, t);
            let delta = s.target_px() - before;
            assert!(delta <= 30.0 * RAPID_FLICK_MAX_MULT + 1e-3);
        }

        // Direction reversal cancels remaining ease and uses 1.0x.
        s.step(0.016);
        let cur = s.offset_px();
        assert!(s.target_px() > cur);
        t += 20;
        s.on_line_delta_ms(-1.0, t);
        assert!((s.target_px() - (cur - 30.0).max(0.0)).abs() < 1e-3);

        // Pause > 120ms resets ramp back to 1.0x.
        s.snap();
        let before = s.target_px();
        s.on_line_delta_ms(1.0, t + 300);
        assert!((s.target_px() - (before + 30.0)).abs() < 1e-3);

        // Non-finite / zero deltas are no-ops.
        assert!(!s.on_line_delta_ms(0.0, t + 310));
        assert!(!s.on_line_delta_ms(f32::NAN, t + 320));
    }
}
