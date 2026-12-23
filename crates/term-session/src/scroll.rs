//! Shared fractional scroll-detent accumulation and TUI mouse-wheel vs primary-screen
//! scrollback dispatch helpers for `glyph-host` and `tinytab-stage`.

use term_cells::{Modes, MouseTracking};
use termd_client::MouseButton;

/// Accumulates fractional scroll deltas (line units or touch/trackpad pixels) into whole integer
/// scroll steps.
///
/// Reversing scroll direction zeroes any stale fractional remainder immediately so reversals
/// respond cleanly without dead-zone lag.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ScrollDetentAccum {
    remainder: f32,
}

impl ScrollDetentAccum {
    /// Create a zeroed scroll-detent accumulator.
    #[must_use]
    pub const fn new() -> Self {
        Self { remainder: 0.0 }
    }

    /// Clear any accumulated fractional remainder (e.g. on pointer leave or drag cancel).
    pub fn reset(&mut self) {
        self.remainder = 0.0;
    }

    /// Current unconsumed fractional remainder.
    #[must_use]
    pub const fn remainder(&self) -> f32 {
        self.remainder
    }

    /// Accumulate `delta` and emit whole steps of size `step_size` (`> 0.0`).
    ///
    /// Non-finite or zero deltas, or non-finite / non-positive `step_size`, return `0` without
    /// mutating the remainder.
    pub fn consume(&mut self, delta: f32, step_size: f32) -> i32 {
        if !delta.is_finite() || delta == 0.0 || !step_size.is_finite() || step_size <= 0.0 {
            return 0;
        }
        if self.remainder != 0.0 && self.remainder.signum() != delta.signum() {
            self.remainder = 0.0;
        }
        self.remainder += delta;
        let raw = (self.remainder / step_size).trunc();
        if !raw.is_finite() || raw == 0.0 {
            return 0;
        }
        let steps = raw.clamp(i32::MIN as f32, i32::MAX as f32) as i32;
        if steps != 0 {
            self.remainder -= (steps as f32) * step_size;
        }
        steps
    }

    /// Accumulate line-unit scroll deltas (`step_size = 1.0`, desktop wheel/trackpad path).
    pub fn consume_lines(&mut self, dy: f32) -> i32 {
        self.consume(dy, 1.0)
    }

    /// Accumulate pixel-unit drag/touch deltas into whole live-terminal scroll detents clamped to
    /// `[-max_abs_steps, max_abs_steps]` (touch/pen path).
    ///
    /// Uses `max(2 * cell_h, 12.0)` per detent for alt-screen / mouse-tracking TUIs and
    /// `max(cell_h, 6.0)` per detent for primary-screen scrollback.
    pub fn consume_pixels(
        &mut self,
        dy_px: f32,
        cell_h: f32,
        is_tui_wheel: bool,
        max_abs_steps: i32,
    ) -> i32 {
        if !cell_h.is_finite() || cell_h <= 0.0 {
            return 0;
        }
        let step_px = if is_tui_wheel {
            (2.0 * cell_h).max(12.0)
        } else {
            cell_h.max(6.0)
        };
        let cap = max_abs_steps.max(0);
        self.consume(dy_px, step_px).clamp(-cap, cap)
    }
}

/// Planned wire dispatch for a quantized terminal scroll step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollDispatch {
    /// Alt-screen or mouse-tracking TUI: send `clicks` SGR wheel button presses.
    MouseWheel { button: MouseButton, clicks: u32 },
    /// Primary-screen shell: send `View::Delta(lines)`.
    ViewDelta(i64),
}

/// Whether `modes` routes scroll gestures to TUI mouse-wheel clicks rather than scrollback.
#[must_use]
pub const fn uses_tui_wheel(modes: &Modes) -> bool {
    modes.alt_screen || !matches!(modes.mouse, MouseTracking::Off)
}

/// Plan how `lines` whole scroll detents (`> 0` scrolls up / older, `< 0` scrolls down / newer)
/// should be dispatched against `modes`, capping TUI mouse-wheel clicks at `max_wheel_clicks`.
#[must_use]
pub fn plan_scroll_dispatch(
    modes: &Modes,
    lines: i64,
    max_wheel_clicks: u32,
) -> Option<ScrollDispatch> {
    if lines == 0 {
        return None;
    }
    if uses_tui_wheel(modes) {
        let button = if lines > 0 {
            MouseButton::WheelUp
        } else {
            MouseButton::WheelDown
        };
        let clicks = lines.unsigned_abs().min(u64::from(max_wheel_clicks)) as u32;
        (clicks > 0).then_some(ScrollDispatch::MouseWheel { button, clicks })
    } else {
        Some(ScrollDispatch::ViewDelta(lines))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detent_accum_quantizes_preserves_fraction_and_zeros_on_reversal() {
        let mut acc = ScrollDetentAccum::new();
        assert_eq!(acc.consume_lines(0.0), 0);
        assert_eq!(acc.consume_lines(f32::NAN), 0);
        assert_eq!(acc.consume_lines(f32::INFINITY), 0);

        assert_eq!(acc.consume_lines(0.4), 0);
        assert_eq!(acc.consume_lines(0.4), 0);
        assert_eq!(acc.consume_lines(0.4), 1);
        assert!((acc.remainder() - 0.2).abs() < 1e-5);

        // Direction reversal clears stale positive remainder immediately.
        assert_eq!(acc.consume_lines(-1.1), -1);
        assert!((acc.remainder() - (-0.1)).abs() < 1e-5);

        acc.reset();
        assert_eq!(acc.remainder(), 0.0);
    }

    #[test]
    fn detent_accum_pixels_scales_for_tui_vs_shell_and_clamps() {
        let mut acc = ScrollDetentAccum::new();
        // Shell: step_px = max(20.0, 6.0) = 20.0.
        assert_eq!(acc.consume_pixels(19.0, 20.0, false, 24), 0);
        assert_eq!(acc.consume_pixels(2.0, 20.0, false, 24), 1);

        // TUI wheel: step_px = max(2 * 20.0, 12.0) = 40.0.
        acc.reset();
        assert_eq!(acc.consume_pixels(35.0, 20.0, true, 24), 0);
        assert_eq!(acc.consume_pixels(10.0, 20.0, true, 24), 1);

        // Large swipe clamps to max_abs_steps.
        acc.reset();
        assert_eq!(acc.consume_pixels(5000.0, 20.0, false, 24), 24);
        assert_eq!(acc.consume_pixels(-5000.0, 20.0, false, 8), -8);
    }

    #[test]
    fn plan_scroll_dispatch_routes_primary_vs_alt_and_mouse_modes() {
        let primary = Modes::default();
        assert!(!uses_tui_wheel(&primary));
        assert_eq!(plan_scroll_dispatch(&primary, 0, 32), None);
        assert_eq!(
            plan_scroll_dispatch(&primary, 3, 32),
            Some(ScrollDispatch::ViewDelta(3))
        );
        assert_eq!(
            plan_scroll_dispatch(&primary, -5, 32),
            Some(ScrollDispatch::ViewDelta(-5))
        );

        let alt = Modes {
            alt_screen: true,
            ..Modes::default()
        };
        assert!(uses_tui_wheel(&alt));
        assert_eq!(
            plan_scroll_dispatch(&alt, 4, 32),
            Some(ScrollDispatch::MouseWheel {
                button: MouseButton::WheelUp,
                clicks: 4,
            })
        );
        assert_eq!(
            plan_scroll_dispatch(&alt, -50, 8),
            Some(ScrollDispatch::MouseWheel {
                button: MouseButton::WheelDown,
                clicks: 8,
            })
        );

        let mouse = Modes {
            mouse: MouseTracking::Button,
            ..Modes::default()
        };
        assert!(uses_tui_wheel(&mouse));
        assert_eq!(
            plan_scroll_dispatch(&mouse, 1, 32),
            Some(ScrollDispatch::MouseWheel {
                button: MouseButton::WheelUp,
                clicks: 1,
            })
        );
    }
}
