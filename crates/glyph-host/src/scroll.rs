//! Reusable native pixel-smooth scroll controller for Stage HUD overlays (`CommandPalette`,
//! and future `Settings`/`Dock`/`Guide`/`Viewer` migration).
//!
//! Input policy:
//! - **Trackpad / continuous pixel scroll (`on_pixel_delta`)**: 100% direct 1:1 zero-lag pixel
//!   translation (`offset_px = (offset_px + delta).clamp(0, max)`), immediately canceling any
//!   active discrete-wheel ease or rapid-flick acceleration so native macOS/libinput inertia is
//!   never hijacked.
//! - **Discrete mouse wheel (`on_line_delta`)**: snappy exponential ease-out (`24.0/s`, ~100ms
//!   settle) with gentle rapid-flick acceleration (consecutive same-direction notches within
//!   `160ms` ramp smoothly up to `2.5x`, resetting immediately on pause or direction reversal).
//! - **Keyboard selection follow (`ensure_visible`)**: brings the selected item span plus a
//!   subtle lookahead margin into view (either animated or immediate snap).
//! - **0 Hz idle (`step`)**: eases `offset_px -> target_px`, snaps within `0.25px`, and returns
//!   `false` once settled so Stage renders zero idle frames.

use std::time::{Duration, Instant};

/// Pixel threshold below which `offset_px` snaps to `target_px` (0 Hz idle).
pub const SCROLL_SNAP_EPSILON_PX: f32 = 0.25;
/// Default discrete wheel step per line notch in logical pixels.
pub const DEFAULT_LINE_HEIGHT_PX: f32 = 34.0;
/// Exponential ease-out rate (1/s) for discrete wheel & keyboard scroll (~100ms settle).
pub const DISCRETE_SCROLL_EASE_RATE: f32 = 24.0;
/// Maximum interval between same-direction discrete notches for rapid-flick acceleration.
pub const RAPID_FLICK_WINDOW: Duration = Duration::from_millis(160);
/// Maximum multiplier for consecutive rapid discrete wheel notches.
pub const RAPID_FLICK_MAX_MULT: f32 = 2.5;
/// Per-notch ramp increment for rapid discrete wheel flicks.
pub const RAPID_FLICK_STEP: f32 = 0.35;

/// Reusable vertical pixel-scroll state for GPU-clipped HUD lists.
#[derive(Clone, Debug)]
pub struct ScrollState {
    offset_px: f32,
    target_px: f32,
    content_height: f32,
    viewport_height: f32,
    line_height_px: f32,
    last_wheel_at: Option<Instant>,
    last_wheel_sign: i8,
    flick_mult: f32,
}

impl Default for ScrollState {
    fn default() -> Self {
        Self::new()
    }
}

impl ScrollState {
    /// Create a zeroed scroll state using [`DEFAULT_LINE_HEIGHT_PX`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_line_height(DEFAULT_LINE_HEIGHT_PX)
    }

    /// Create a zeroed scroll state with a custom per-line discrete wheel step (logical px).
    #[must_use]
    pub fn with_line_height(line_height_px: f32) -> Self {
        let line_height_px = if line_height_px.is_finite() && line_height_px > 0.0 {
            line_height_px
        } else {
            DEFAULT_LINE_HEIGHT_PX
        };
        Self {
            offset_px: 0.0,
            target_px: 0.0,
            content_height: 0.0,
            viewport_height: 0.0,
            line_height_px,
            last_wheel_at: None,
            last_wheel_sign: 0,
            flick_mult: 1.0,
        }
    }

    /// Current rendered vertical scroll offset in logical pixels (`0.0..=max_scroll_px()`).
    #[must_use]
    pub fn offset_px(&self) -> f32 {
        self.offset_px
    }

    /// Current target vertical scroll offset in logical pixels (`0.0..=max_scroll_px()`).
    #[cfg(test)]
    #[must_use]
    pub fn target_px(&self) -> f32 {
        self.target_px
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

    /// Whether an active ease animation is still settling toward `target_px`.
    #[must_use]
    pub fn is_animating(&self) -> bool {
        (self.target_px - self.offset_px).abs() > SCROLL_SNAP_EPSILON_PX
    }

    /// Reset scroll position to top (`0.0`) and clear any active ease or flick ramp.
    pub fn reset(&mut self) {
        self.offset_px = 0.0;
        self.target_px = 0.0;
        self.clear_flick();
    }

    /// Jump immediately to `px` (clamped to valid bounds) and cancel active ease / flick ramp.
    #[cfg(test)]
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

    /// Snap any in-flight ease immediately to `target_px` (e.g. when `anim.enabled == false`).
    pub fn snap(&mut self) -> bool {
        let changed = (self.offset_px - self.target_px).abs() > 1e-4;
        self.offset_px = self.target_px.clamp(0.0, self.max_scroll_px());
        self.target_px = self.offset_px;
        changed
    }

    /// Apply a continuous trackpad / pixel scroll delta in logical pixels (`> 0` scrolls down,
    /// `< 0` scrolls up). Always 1:1 direct zero-lag and cancels active discrete-wheel ease/flick.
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

    /// Apply a discrete mouse-wheel delta in lines (`> 0` scrolls down, `< 0` scrolls up) with
    /// snappy exponential ease-out and gentle rapid-flick acceleration (up to `2.5x`, resetting
    /// immediately on pause > 160ms or direction reversal).
    pub fn on_line_delta(&mut self, lines_y: f32, now: Instant) -> bool {
        if !lines_y.is_finite() || lines_y == 0.0 {
            return false;
        }
        let sign: i8 = if lines_y > 0.0 { 1 } else { -1 };
        let consecutive_same_dir = self.last_wheel_sign == sign
            && self
                .last_wheel_at
                .is_some_and(|t| now.saturating_duration_since(t) <= RAPID_FLICK_WINDOW);
        if consecutive_same_dir {
            self.flick_mult = (self.flick_mult + RAPID_FLICK_STEP).min(RAPID_FLICK_MAX_MULT);
        } else {
            let reversed = self.last_wheel_sign != 0 && self.last_wheel_sign != sign;
            self.flick_mult = 1.0;
            if reversed {
                // Reversing wheel direction cancels any remaining forward ease immediately.
                self.target_px = self.offset_px;
            }
        }
        self.last_wheel_sign = sign;
        self.last_wheel_at = Some(now);

        let max = self.max_scroll_px();
        let delta_px = lines_y * self.line_height_px * self.flick_mult;
        let next_target = (self.target_px + delta_px).clamp(0.0, max);
        let changed = (self.target_px - next_target).abs() > 1e-4;
        self.target_px = next_target;
        changed || self.is_animating()
    }

    /// Ensure content vertical span `[y0, y1]` (plus a bounded `lookahead_px` breathing margin)
    /// stays visible inside the scroll viewport. Snaps immediately when `!animate`.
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

        let mut next = self.target_px;
        if desired_top < next {
            next = desired_top;
        } else if desired_bottom > next + self.viewport_height {
            next = desired_bottom - self.viewport_height;
        }
        next = next.clamp(0.0, self.max_scroll_px());
        self.clear_flick();

        if !animate {
            let changed =
                (self.offset_px - next).abs() > 1e-4 || (self.target_px - next).abs() > 1e-4;
            self.offset_px = next;
            self.target_px = next;
            changed
        } else {
            let changed = (self.target_px - next).abs() > 1e-4;
            self.target_px = next;
            changed || self.is_animating()
        }
    }

    /// Advance exponential ease-out by `dt_secs`. Snaps within [`SCROLL_SNAP_EPSILON_PX`] and
    /// returns `false` when fully settled (0 Hz idle).
    pub fn step(&mut self, dt_secs: f32) -> bool {
        let max = self.max_scroll_px();
        self.offset_px = self.offset_px.clamp(0.0, max);
        self.target_px = self.target_px.clamp(0.0, max);

        let diff = self.target_px - self.offset_px;
        if !diff.is_finite() || diff.abs() <= SCROLL_SNAP_EPSILON_PX {
            self.offset_px = self.target_px;
            return false;
        }
        let dt = if dt_secs.is_finite() {
            dt_secs.clamp(0.0, 0.1)
        } else {
            0.0
        };
        let alpha = 1.0 - (-DISCRETE_SCROLL_EASE_RATE * dt).exp();
        let prev = self.offset_px;
        let next = (prev + diff * alpha).clamp(0.0, max);
        if (alpha > 0.0 && next == prev) || (self.target_px - next).abs() <= SCROLL_SNAP_EPSILON_PX
        {
            self.offset_px = self.target_px;
            false
        } else {
            self.offset_px = next;
            true
        }
    }

    fn clear_flick(&mut self) {
        self.last_wheel_at = None;
        self.last_wheel_sign = 0;
        self.flick_mult = 1.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixel_delta_is_exact_1_to_1_zero_lag_and_cancels_wheel_ease() {
        let mut s = ScrollState::new();
        s.set_bounds(1200.0, 400.0);
        let t0 = Instant::now();

        // Start a discrete wheel ease first.
        assert!(s.on_line_delta(2.0, t0));
        assert!(s.is_animating());
        assert_eq!(s.offset_px(), 0.0);
        assert!((s.target_px() - 2.0 * DEFAULT_LINE_HEIGHT_PX).abs() < 1e-3);

        // Continuous trackpad pixel scroll jumps 1:1 from offset_px and cancels the ease.
        assert!(s.on_pixel_delta(37.5));
        assert!((s.offset_px() - 37.5).abs() < 1e-4);
        assert!((s.target_px() - 37.5).abs() < 1e-4);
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

        // Rapid notches within 160ms ramp up toward 2.5x.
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
                "accel must cap at 2.5x, got {delta}"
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

        // Pause longer than 160ms resets acceleration back to 1.0x.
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
}
