//! macOS native top-left window traffic-light placement and titlebar/dock inset geometry.
//!
//! Pure layout and AppKit superview coordinate conversion helpers live here unconditionally so
//! both Linux and macOS unit-test the exact geometry; AppKit `NSWindow::standardWindowButton:`
//! positioning runs only under `#[cfg(target_os = "macos")]`.

use winit::window::Window;

/// Standard horizontal center-to-center spacing (logical pt) between macOS traffic-light buttons.
pub const DEFAULT_BUTTON_PITCH_PT: f32 = 20.0;
/// Standard diameter (logical pt) of a macOS traffic-light button.
pub const DEFAULT_BUTTON_SIZE_PT: f32 = 12.0;
/// Horizontal breathing room (logical pt) between the leading pane's left border (`x = pad`) and
/// the red close button's left edge.
pub const ORIGIN_X_CUSHION_PT: f32 = 10.0;
/// Horizontal breathing room (logical pt) past the rightmost (green zoom) traffic-light button
/// before inner titlebar items or the expanded left dock header begin.
pub const TRAILING_CUSHION_PT: f32 = 10.0;
/// Vertical slack (logical pt) below the leading pane's titlebar bottom for the top band where
/// titlebars translate horizontally to clear the traffic lights.
pub const BAND_HEIGHT_SLACK_PT: f32 = 4.0;
/// Default Stage outer workspace padding (logical pt).
pub const DEFAULT_PAD_PT: f32 = 8.0;
/// Default Stage titlebar height (logical pt).
pub const DEFAULT_TITLEBAR_HEIGHT_PT: f32 = 24.0;
/// Upper bound (logical pt) when expanding AppKit's transparent titlebar container to accommodate
/// larger user-configured `wm.pad` / `theme.titlebar_height` values.
#[cfg_attr(
    all(not(target_os = "macos"), not(test)),
    expect(
        dead_code,
        reason = "used by macOS AppKit titlebar container expansion and cross-platform unit tests"
    )
)]
const MAX_TITLEBAR_CONTAINER_HEIGHT_PT: f64 = 64.0;

/// Desired placement and clearance metrics for macOS native window traffic lights in top-left
/// logical window coordinates (`+X` right, `+Y` down from the window's top edge).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrafficLightLayout {
    /// Left edge of the red close button (window logical pt from left).
    pub origin_x: f32,
    /// Vertical center of the three traffic-light buttons (window logical pt from top).
    pub center_y: f32,
    /// Horizontal spacing between adjacent buttons (typically `20.0` pt).
    pub button_pitch: f32,
    /// Nominal button diameter (typically `12.0` pt).
    pub button_size: f32,
    /// Horizontal logical px from window left edge to clear buttons + trailing cushion.
    pub leading_inset: f32,
    /// Vertical logical px from window top where titlebar horizontal translation applies.
    pub band_height: f32,
}

impl TrafficLightLayout {
    /// Compute traffic-light target placement and clearance metrics from Stage's workspace outer
    /// `pad` and `titlebar_height` (both in logical pt).
    #[must_use]
    pub fn for_chrome(pad: f32, titlebar_height: f32) -> Self {
        let pad = if pad.is_finite() {
            pad.max(0.0)
        } else {
            DEFAULT_PAD_PT
        };
        let titlebar_height = if titlebar_height.is_finite() {
            titlebar_height.max(12.0)
        } else {
            DEFAULT_TITLEBAR_HEIGHT_PT
        };
        let button_pitch = DEFAULT_BUTTON_PITCH_PT;
        let button_size = DEFAULT_BUTTON_SIZE_PT;
        let origin_x = pad + ORIGIN_X_CUSHION_PT;
        let min_center_y = button_size * 0.5 + 2.0;
        let center_y = (pad + titlebar_height * 0.5).max(min_center_y);
        let nominal_right = origin_x + 2.0 * button_pitch + button_size;
        let leading_inset = Self::leading_inset_from_right_edge(nominal_right);
        let band_height = (pad + titlebar_height + BAND_HEIGHT_SLACK_PT)
            .max(center_y + button_size * 0.5 + BAND_HEIGHT_SLACK_PT);
        Self {
            origin_x,
            center_y,
            button_pitch,
            button_size,
            leading_inset,
            band_height,
        }
    }

    /// Derive `leading_inset` from the measured rightmost traffic-light edge (window logical pt).
    #[must_use]
    pub fn leading_inset_from_right_edge(right_edge_x: f32) -> f32 {
        if right_edge_x.is_finite() && right_edge_x > 0.0 {
            right_edge_x + TRAILING_CUSHION_PT
        } else {
            0.0
        }
    }

    /// Desired top-left logical window coordinates `(left_x, center_y)` for button index
    /// `index` (`0` = Close, `1` = Miniaturize, `2` = Zoom).
    #[cfg_attr(
        all(not(target_os = "macos"), not(test)),
        expect(
            dead_code,
            reason = "used by macOS AppKit traffic-light positioning and cross-platform unit tests"
        )
    )]
    #[must_use]
    pub fn button_target(self, index: usize) -> (f32, f32) {
        (
            self.origin_x + index as f32 * self.button_pitch,
            self.center_y,
        )
    }
}

impl Default for TrafficLightLayout {
    fn default() -> Self {
        Self::for_chrome(DEFAULT_PAD_PT, DEFAULT_TITLEBAR_HEIGHT_PT)
    }
}

/// Convert a desired button placement `(target_left_x, target_center_y)` in top-left logical
/// window coordinates into a button's `frame.origin` inside its AppKit `NSView` superview.
///
/// - `window_height`: full `NSWindow.frame.size.height` in logical pt.
/// - `superview_window_frame`: `(origin_x, origin_y, width, height)` of the superview in AppKit
///   window-base coordinates (origin at bottom-left, `+Y` up), obtained via
///   `superview.convertRect_toView(superview.bounds(), None)`.
/// - `superview_bounds`: `(origin_x, origin_y, width, height)` of `superview.bounds()`.
/// - `superview_is_flipped`: `superview.isFlipped()` (`false` = `+Y` up, `true` = `+Y` down).
/// - `button_size`: native `(width, height)` preserved from `button.frame().size`.
#[cfg_attr(
    all(not(target_os = "macos"), not(test)),
    expect(
        dead_code,
        reason = "used by macOS AppKit traffic-light positioning and cross-platform unit tests"
    )
)]
#[must_use]
pub(crate) fn compute_superview_button_origin(
    window_height: f64,
    superview_window_frame: (f64, f64, f64, f64),
    superview_bounds: (f64, f64, f64, f64),
    superview_is_flipped: bool,
    target_left_x: f64,
    target_center_y: f64,
    button_size: (f64, f64),
) -> (f64, f64) {
    let (sv_wx, sv_wy, _sv_ww, sv_wh) = superview_window_frame;
    let (sv_bx, sv_by, sv_bw, sv_bh) = superview_bounds;
    let (bw, bh) = button_size;

    // Top-left window coords (+Y down) -> AppKit window-base coords (+Y up, origin bottom-left).
    let win_center_y = window_height - target_center_y;

    let raw_x = sv_bx + (target_left_x - sv_wx);
    let raw_y = if superview_is_flipped {
        // Top of superview in window-base coords is `sv_wy + sv_wh`.
        let dist_from_sv_top = (sv_wy + sv_wh) - win_center_y;
        sv_by + dist_from_sv_top - bh * 0.5
    } else {
        // Bottom of superview in window-base coords is `sv_wy`.
        let dist_from_sv_bottom = win_center_y - sv_wy;
        sv_by + dist_from_sv_bottom - bh * 0.5
    };

    // Clamp inside superview bounds so buttons always remain inside hit-testable bounds.
    let max_x = (sv_bx + sv_bw - bw).max(sv_bx);
    let max_y = (sv_by + sv_bh - bh).max(sv_by);
    (raw_x.clamp(sv_bx, max_x), raw_y.clamp(sv_by, max_y))
}

/// Compute an updated top-anchored frame `(x, y, width, height)` for AppKit's transparent
/// `NSTitlebarContainerView` when `needed_height` exceeds its current height, handling both
/// unflipped (`+Y` up) and flipped (`+Y` down) parent views. Returns `None` if no resize is
/// needed or if the container already spans the full window height.
#[cfg_attr(
    all(not(target_os = "macos"), not(test)),
    expect(
        dead_code,
        reason = "used by macOS AppKit titlebar container expansion and cross-platform unit tests"
    )
)]
#[must_use]
pub(crate) fn compute_expanded_container_frame(
    container_frame: (f64, f64, f64, f64),
    parent_height: f64,
    parent_is_flipped: bool,
    needed_height: f64,
) -> Option<(f64, f64, f64, f64)> {
    let (cx, cy, cw, ch) = container_frame;
    if !parent_height.is_finite()
        || !needed_height.is_finite()
        || parent_height <= 1.0
        || ch >= parent_height - 1.0
    {
        return None;
    }
    let clamped_need = needed_height
        .ceil()
        .clamp(ch, MAX_TITLEBAR_CONTAINER_HEIGHT_PT)
        .min(parent_height);
    if clamped_need <= ch + 0.5 {
        return None;
    }
    let new_y = if parent_is_flipped {
        cy
    } else {
        (cy + ch - clamped_need).max(0.0)
    };
    Some((cx, new_y, cw, clamped_need))
}

/// Result of applying or inspecting native macOS traffic-light button placement on one window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrafficLightApplyResult {
    /// Measured horizontal clearance (logical px from window left edge), or `0.0` while in
    /// macOS native fullscreen.
    pub leading_inset: f32,
    /// Whether the OS window currently carries `NSWindowStyleMask::FullScreen`.
    pub native_fullscreen: bool,
}

/// Per-output tracked macOS traffic-light clearance and native-fullscreen transition flag.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TrafficLightWindowState {
    /// Last measured horizontal clearance (logical px from window left edge), or `None` when not
    /// measured on this host (falls back to [`TrafficLightLayout::leading_inset`]).
    pub leading_inset: Option<f32>,
    /// True while the OS window was last observed with `NSWindowStyleMask::FullScreen`, so the
    /// next `Moved` / `Focused` / `RedrawRequested` after exiting native fullscreen detects the
    /// mask drop and re-applies `standardWindowButton:` placement cleanly.
    pub was_native_fullscreen: bool,
}

impl TrafficLightWindowState {
    /// Record an [`apply_macos_traffic_lights`] outcome, returning `true` when `leading_inset`
    /// changed (meaning titlebars and the left dock should redraw).
    pub fn record(&mut self, result: Option<TrafficLightApplyResult>) -> bool {
        let Some(res) = result else {
            return false;
        };
        let changed = self.leading_inset.map(f32::to_bits) != Some(res.leading_inset.to_bits());
        self.leading_inset = Some(res.leading_inset);
        self.was_native_fullscreen = res.native_fullscreen;
        changed
    }

    /// Zero-cost when `was_native_fullscreen == false`. When `was_native_fullscreen == true`,
    /// checks whether the window has left native fullscreen and, if so, re-applies placement and
    /// returns `true` when `leading_inset` changed.
    pub fn reconcile_native_fullscreen_exit_with(
        &mut self,
        is_still_fullscreen: impl FnOnce() -> Option<bool>,
        reapply: impl FnOnce() -> Option<TrafficLightApplyResult>,
    ) -> bool {
        if !self.was_native_fullscreen {
            return false;
        }
        match is_still_fullscreen() {
            Some(true) => false,
            Some(false) => {
                self.was_native_fullscreen = false;
                self.record(reapply())
            }
            None => false,
        }
    }
}

/// Query whether `window`'s underlying macOS `NSWindow` currently has
/// `NSWindowStyleMask::FullScreen` set (`None` on non-macOS hosts or off main thread).
#[cfg(target_os = "macos")]
#[must_use]
pub fn is_macos_native_fullscreen(window: &Window) -> Option<bool> {
    use objc2::rc::Retained;
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSView, NSWindow, NSWindowStyleMask};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let _mtm = MainThreadMarker::new()?;
    let RawWindowHandle::AppKit(handle) = window.window_handle().ok()?.as_raw() else {
        return None;
    };
    // SAFETY:
    // - Main-thread execution is verified via `MainThreadMarker::new()`.
    // - `winit` guarantees `AppKitWindowHandle::ns_view` points to a live `NSView` for the
    //   duration of `&Window`.
    let ns_view: &NSView = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
    let ns_window: Retained<NSWindow> = ns_view.window()?;
    Some(
        ns_window
            .styleMask()
            .contains(NSWindowStyleMask::FullScreen),
    )
}

/// Non-macOS no-op stub returning `None`.
#[cfg(not(target_os = "macos"))]
#[must_use]
pub fn is_macos_native_fullscreen(_window: &Window) -> Option<bool> {
    None
}

/// Position the three standard macOS window traffic-light buttons on `window` according to
/// `layout`, returning the live measured [`TrafficLightApplyResult`] (`leading_inset: 0.0`,
/// `native_fullscreen: true` while in macOS native fullscreen). Returns `None` on non-macOS hosts
/// or if the AppKit buttons cannot be inspected.
#[cfg(target_os = "macos")]
pub fn apply_macos_traffic_lights(
    window: &Window,
    layout: TrafficLightLayout,
) -> Option<TrafficLightApplyResult> {
    use objc2::rc::Retained;
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSButton, NSView, NSWindow, NSWindowButton, NSWindowStyleMask};
    use objc2_foundation::{NSPoint, NSRect, NSSize};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let _mtm = MainThreadMarker::new()?;
    let RawWindowHandle::AppKit(handle) = window.window_handle().ok()?.as_raw() else {
        return None;
    };
    // SAFETY:
    // - Main-thread execution is verified via `MainThreadMarker::new()`.
    // - `winit` guarantees `AppKitWindowHandle::ns_view` points to a live `NSView` for the
    //   duration of `&Window`.
    let ns_view: &NSView = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
    let ns_window: Retained<NSWindow> = ns_view.window()?;

    // In macOS native fullscreen Spaces, AppKit moves traffic lights into its auto-hiding menu
    // bar overlay rather than overlapping the window's top-left corner.
    if ns_window
        .styleMask()
        .contains(NSWindowStyleMask::FullScreen)
    {
        return Some(TrafficLightApplyResult {
            leading_inset: 0.0,
            native_fullscreen: true,
        });
    }

    let window_height = ns_window.frame().size.height;
    if !window_height.is_finite() || window_height <= 1.0 {
        return None;
    }

    let buttons: [Retained<NSButton>; 3] = [
        ns_window.standardWindowButton(NSWindowButton::CloseButton)?,
        ns_window.standardWindowButton(NSWindowButton::MiniaturizeButton)?,
        ns_window.standardWindowButton(NSWindowButton::ZoomButton)?,
    ];

    let max_bh = buttons
        .iter()
        .map(|b| b.frame().size.height)
        .fold(f64::from(layout.button_size), f64::max);
    let needed_height = f64::from(layout.center_y) + max_bh * 0.5 + 2.0;

    // SAFETY: `buttons[0]` is a live `NSWindowButton` owned by `ns_window` on the main thread,
    // so its `superview` (`NSTitlebarView`) remains alive for this main-thread call.
    if let Some(titlebar_view) = unsafe { buttons[0].superview() } {
        // SAFETY: `titlebar_view` is a retained live `NSView` on the main thread, so its
        // `superview` (`NSTitlebarContainerView`) remains alive for this main-thread call.
        if let Some(container) = unsafe { titlebar_view.superview() } {
            // SAFETY: `container` is a retained live `NSView` on the main thread, so its
            // `superview` (`NSThemeFrame`) remains alive for this main-thread call.
            let parent = unsafe { container.superview() };
            let parent_height = parent
                .as_ref()
                .map_or(window_height, |p| p.bounds().size.height);
            let parent_flipped = parent.as_ref().is_some_and(|p| p.isFlipped());
            let cf = container.frame();
            if let Some((nx, ny, nw, nh)) = compute_expanded_container_frame(
                (cf.origin.x, cf.origin.y, cf.size.width, cf.size.height),
                parent_height,
                parent_flipped,
                needed_height,
            ) {
                container.setFrame(NSRect::new(NSPoint::new(nx, ny), NSSize::new(nw, nh)));
                titlebar_view.setFrame(container.bounds());
            }
        }
    }

    let mut max_right_x = 0.0_f64;
    let mut dirty_superview: Option<Retained<NSView>> = None;
    for (idx, btn) in buttons.iter().enumerate() {
        // SAFETY: `btn` is a live main-thread `NSButton` owned by `ns_window`.
        let sv = unsafe { btn.superview() }?;
        let btn_frame = btn.frame();
        let sv_bounds = sv.bounds();
        let sv_win = sv.convertRect_toView(sv_bounds, None);
        let flipped = sv.isFlipped();
        let (target_x, target_cy) = layout.button_target(idx);
        let (ox, oy) = compute_superview_button_origin(
            window_height,
            (
                sv_win.origin.x,
                sv_win.origin.y,
                sv_win.size.width,
                sv_win.size.height,
            ),
            (
                sv_bounds.origin.x,
                sv_bounds.origin.y,
                sv_bounds.size.width,
                sv_bounds.size.height,
            ),
            flipped,
            f64::from(target_x),
            f64::from(target_cy),
            (btn_frame.size.width, btn_frame.size.height),
        );
        btn.setFrameOrigin(NSPoint::new(ox, oy));
        let placed_win = sv.convertRect_toView(btn.frame(), None);
        max_right_x = max_right_x.max(placed_win.origin.x + placed_win.size.width);
        if dirty_superview.is_none() {
            dirty_superview = Some(sv);
        }
    }
    if let Some(sv) = dirty_superview {
        sv.setNeedsDisplay(true);
    }

    Some(TrafficLightApplyResult {
        leading_inset: TrafficLightLayout::leading_inset_from_right_edge(max_right_x as f32),
        native_fullscreen: false,
    })
}

/// Non-macOS no-op stub returning `None` so callers fall back to [`TrafficLightLayout`].
#[cfg(not(target_os = "macos"))]
pub fn apply_macos_traffic_lights(
    _window: &Window,
    _layout: TrafficLightLayout,
) -> Option<TrafficLightApplyResult> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32) {
        assert!((a - b).abs() < 1e-4, "{a} != {b}");
    }

    fn close64(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-6, "{a} != {b}");
    }

    #[test]
    fn default_layout_centers_traffic_lights_on_default_pane_titlebar_with_real_padding() {
        let layout = TrafficLightLayout::default();
        // Default pad = 8, titlebar_height = 24:
        // - origin_x = 8 + 10 = 18pt (10pt clear of the leading pane's left border at x = 8)
        // - center_y = 8 + 24/2 = 20pt (dead-centered on the 24px titlebar y in [8, 32])
        // - zoom right edge = 18 + 2*20 + 12 = 70pt -> + 10pt cushion = 80pt leading inset
        // - band_height = 8 + 24 + 4 = 36pt
        close(layout.origin_x, 18.0);
        close(layout.center_y, 20.0);
        close(layout.button_pitch, 20.0);
        close(layout.button_size, 12.0);
        close(layout.leading_inset, 80.0);
        close(layout.band_height, 36.0);
        assert_eq!(layout.button_target(0), (18.0, 20.0));
        assert_eq!(layout.button_target(1), (38.0, 20.0));
        assert_eq!(layout.button_target(2), (58.0, 20.0));
    }

    #[test]
    fn custom_chrome_metrics_scale_origin_center_inset_and_band_cleanly() {
        let tall = TrafficLightLayout::for_chrome(14.0, 32.0);
        close(tall.origin_x, 24.0);
        close(tall.center_y, 30.0);
        close(tall.leading_inset, 86.0);
        close(tall.band_height, 50.0);

        // Zero pad and tiny titlebar still keep traffic lights below the top edge with cushion.
        let tight = TrafficLightLayout::for_chrome(0.0, 12.0);
        close(tight.origin_x, 10.0);
        assert!(tight.center_y >= tight.button_size * 0.5 + 2.0);
        assert!(tight.band_height >= tight.center_y + tight.button_size * 0.5);

        // Non-finite or negative inputs sanitize safely.
        let bad = TrafficLightLayout::for_chrome(f32::NAN, -20.0);
        close(bad.origin_x, 18.0);
        assert!(bad.center_y.is_finite() && bad.leading_inset.is_finite());
    }

    #[test]
    fn superview_button_origin_handles_unflipped_and_flipped_appkit_views_without_y_inversion() {
        let win_h = 800.0;
        // Standard 28pt NSTitlebarView anchored at top of an 800pt window:
        // AppKit window-base Y spans [772, 800] (top-left stage Y spans [0, 28]).
        let sv_win_frame = (0.0, 772.0, 1280.0, 28.0);
        let sv_bounds = (0.0, 0.0, 1280.0, 28.0);

        // 1. Unflipped superview (+Y up) with 12x12 button at (18, center_y = 20):
        //    stage Y in [14, 26] => win-base Y in [774, 786] => sv Y in [2, 14] => origin.y = 2.
        let (ux, uy) = compute_superview_button_origin(
            win_h,
            sv_win_frame,
            sv_bounds,
            false,
            18.0,
            20.0,
            (12.0, 12.0),
        );
        close64(ux, 18.0);
        close64(uy, 2.0);
        // Round-trip back to Stage top-left center Y.
        let round_trip_unflipped_cy = win_h - (sv_win_frame.1 + uy + 6.0);
        close64(round_trip_unflipped_cy, 20.0);

        // 2. Unflipped superview with 14x16 native AppKit button at (18, center_y = 20):
        //    stage Y in [12, 28] => win-base Y in [772, 788] => sv Y in [0, 16] => origin.y = 0.
        let (ux16, uy16) = compute_superview_button_origin(
            win_h,
            sv_win_frame,
            sv_bounds,
            false,
            18.0,
            20.0,
            (14.0, 16.0),
        );
        close64(ux16, 18.0);
        close64(uy16, 0.0);
        close64(win_h - (sv_win_frame.1 + uy16 + 8.0), 20.0);

        // 3. Flipped superview (+Y down) with 12x12 button at (18, center_y = 20):
        //    stage Y in [14, 26] => sv Y in [14, 26] => origin.y = 14.
        let (fx, fy) = compute_superview_button_origin(
            win_h,
            sv_win_frame,
            sv_bounds,
            true,
            18.0,
            20.0,
            (12.0, 12.0),
        );
        close64(fx, 18.0);
        close64(fy, 14.0);
        let round_trip_flipped_cy = win_h - ((sv_win_frame.1 + sv_win_frame.3) - (fy + 6.0));
        close64(round_trip_flipped_cy, 20.0);

        // 4. Non-zero superview window X origin shifts button X into local superview coords.
        let (sx, _) = compute_superview_button_origin(
            win_h,
            (7.0, 772.0, 1200.0, 28.0),
            sv_bounds,
            false,
            18.0,
            20.0,
            (12.0, 12.0),
        );
        close64(sx, 11.0);

        // 5. Target below a short superview clamps cleanly inside superview bounds (never < 0).
        let (_, cy_clamped) = compute_superview_button_origin(
            win_h,
            sv_win_frame,
            sv_bounds,
            false,
            18.0,
            40.0,
            (12.0, 12.0),
        );
        close64(cy_clamped, 0.0);
    }

    #[test]
    fn expanded_container_frame_grows_downward_for_both_unflipped_and_flipped_parents() {
        // Default 28pt container already covers 28pt need -> no-op.
        assert_eq!(
            compute_expanded_container_frame((0.0, 772.0, 1280.0, 28.0), 800.0, false, 28.0),
            None
        );
        // Unflipped parent: growing from 28pt to 38pt moves origin.y from 772 down to 762.
        assert_eq!(
            compute_expanded_container_frame((0.0, 772.0, 1280.0, 28.0), 800.0, false, 38.0),
            Some((0.0, 762.0, 1280.0, 38.0))
        );
        // Flipped parent: top origin.y stays 0 while height grows to 38pt.
        assert_eq!(
            compute_expanded_container_frame((0.0, 0.0, 1280.0, 28.0), 800.0, true, 38.0),
            Some((0.0, 0.0, 1280.0, 38.0))
        );
        // Full-window view is never resized as a titlebar container.
        assert_eq!(
            compute_expanded_container_frame((0.0, 0.0, 1280.0, 800.0), 800.0, false, 38.0),
            None
        );
    }

    #[test]
    fn native_fullscreen_exit_reconciler_reapplies_buttons_and_stays_zero_cost_when_windowed() {
        let mut st = TrafficLightWindowState::default();
        // Windowed boot sets measured inset and leaves `was_native_fullscreen == false`.
        assert!(st.record(Some(TrafficLightApplyResult {
            leading_inset: 82.0,
            native_fullscreen: false,
        })));
        assert!(!st.was_native_fullscreen);
        assert_eq!(st.leading_inset, Some(82.0));

        // While windowed, reconcile takes the zero-cost fast path without touching AppKit.
        let mut probed = false;
        assert!(!st.reconcile_native_fullscreen_exit_with(
            || {
                probed = true;
                Some(false)
            },
            || unreachable!("must not re-apply while not exiting native fullscreen")
        ));
        assert!(!probed);

        // Entering native macOS fullscreen zeroes inset and arms `was_native_fullscreen`.
        assert!(st.record(Some(TrafficLightApplyResult {
            leading_inset: 0.0,
            native_fullscreen: true,
        })));
        assert!(st.was_native_fullscreen);
        assert_eq!(st.leading_inset, Some(0.0));

        // While still in native fullscreen, reconcile stays armed and does not re-apply.
        assert!(!st.reconcile_native_fullscreen_exit_with(
            || Some(true),
            || unreachable!("must not re-apply while FullScreen style mask is still set")
        ));
        assert!(st.was_native_fullscreen);

        // Once the style mask drops FullScreen, reconcile re-applies buttons, clears the flag,
        // restores the measured inset, and reports changed = true for immediate redraw.
        let mut reapplied = false;
        assert!(st.reconcile_native_fullscreen_exit_with(
            || Some(false),
            || {
                reapplied = true;
                Some(TrafficLightApplyResult {
                    leading_inset: 82.0,
                    native_fullscreen: false,
                })
            }
        ));
        assert!(reapplied);
        assert!(!st.was_native_fullscreen);
        assert_eq!(st.leading_inset, Some(82.0));
    }
}
