//! Pure headless test harness ([`AppTestHarness`]) wrapping
//! [`glyph_ui::SurfaceTestHarness`]`<`[`KitSurface`]`<A>>`.
//!
//! Always compiled (including under `--no-default-features`) with zero GPU or OS window
//! dependencies.

use glyph_ui::kit::{GlyphApp, KitSurface};
use glyph_ui::{
    AuditConfig, DesktopThemeBase, SurfaceEvent, SurfaceFrame, SurfaceFrameReport,
    SurfaceTestHarness, ThemePreference, ThemeState, UiEvent, UiTape, WakeRequest, THEME_PRESETS,
};

/// Ergonomic headless test harness for any [`GlyphApp`].
///
/// Replays [`UiTape`] sequences, injects typed worker events, tests focus/visibility transitions,
/// audits both `main` and `overlay` layers (strict + opt-in two-tier WCAG contrast), verifies
/// render idempotence and 0 Hz idle, and sweeps all 12 curated presets across arbitrary viewports.
pub struct AppTestHarness<A: GlyphApp> {
    inner: SurfaceTestHarness<KitSurface<A>>,
}

impl<A: GlyphApp> AppTestHarness<A> {
    /// Construct a deterministic headless harness for `app` at logical `size` (fixture mode,
    /// built-in dark desktop base, zero disk I/O, [`AuditConfig::strict`]).
    #[must_use]
    pub fn new(app: A, size: (f32, f32)) -> Self {
        let surface = KitSurface::with_fixture(app, true);
        Self {
            inner: SurfaceTestHarness::new(surface, size),
        }
    }

    /// Resize the harness surface to logical `size` via a [`UiEvent::Resize`] step.
    #[must_use]
    pub fn with_size(mut self, size: (f32, f32)) -> Self {
        self.inner.step_ui_event(&UiEvent::Resize {
            width: size.0,
            height: size.1,
        });
        self
    }

    /// Enable the opt-in two-tier WCAG contrast audit (`4.5` primary / `2.8` muted) and re-audit
    /// the current frame.
    #[must_use]
    pub fn with_contrast_audit(mut self) -> Self {
        self.inner = self.inner.with_contrast_audit();
        self
    }

    /// Replace the [`AuditConfig`] and re-audit the current frame.
    #[must_use]
    pub fn with_audit_config(mut self, cfg: AuditConfig) -> Self {
        self.inner = self.inner.with_audit_config(cfg);
        self
    }

    /// Shared reference to the hosted [`GlyphApp`].
    #[inline]
    #[must_use]
    pub fn app(&self) -> &A {
        self.inner.surface.app()
    }

    /// Mutable reference to the hosted [`GlyphApp`].
    #[inline]
    pub fn app_mut(&mut self) -> &mut A {
        self.inner.surface.app_mut()
    }

    /// Shared reference to the underlying [`KitSurface`].
    #[inline]
    #[must_use]
    pub const fn surface(&self) -> &KitSurface<A> {
        &self.inner.surface
    }

    /// Mutable reference to the underlying [`KitSurface`].
    #[inline]
    pub fn surface_mut(&mut self) -> &mut KitSurface<A> {
        &mut self.inner.surface
    }

    /// Shared reference to the underlying Layer-1 [`SurfaceTestHarness`].
    #[inline]
    #[must_use]
    pub const fn inner(&self) -> &SurfaceTestHarness<KitSurface<A>> {
        &self.inner
    }

    /// Mutable reference to the underlying Layer-1 [`SurfaceTestHarness`].
    #[inline]
    pub fn inner_mut(&mut self) -> &mut SurfaceTestHarness<KitSurface<A>> {
        &mut self.inner
    }

    /// Most recently rendered [`SurfaceFrame`].
    #[inline]
    #[must_use]
    pub const fn last_frame(&self) -> Option<&SurfaceFrame> {
        self.inner.last_frame.as_ref()
    }

    /// All recorded [`SurfaceFrameReport`] entries.
    #[inline]
    #[must_use]
    pub fn reports(&self) -> &[SurfaceFrameReport] {
        &self.inner.reports
    }

    /// Total audit warnings collected across all recorded frames and layers.
    #[must_use]
    pub fn total_warnings(&self) -> usize {
        self.inner.total_warnings()
    }

    /// Latest [`WakeRequest`] emitted by the surface.
    #[must_use]
    pub const fn last_wake(&self) -> WakeRequest {
        self.inner.last_wake()
    }

    /// Enqueue a typed background worker event and pump [`SurfaceEvent::Wake`].
    pub fn inject_worker_event(&mut self, event: A::Event) -> &SurfaceFrameReport {
        let _ = self.inner.surface.inject_event(event);
        self.inner.pump_wake()
    }

    /// Deliver [`SurfaceEvent::Focus`] and update the host environment snapshot.
    pub fn set_focused(&mut self, focused: bool) -> &SurfaceFrameReport {
        self.inner.set_focused(focused)
    }

    /// Deliver [`SurfaceEvent::Visibility`] and update the host environment snapshot.
    pub fn set_visible(&mut self, visible: bool) -> &SurfaceFrameReport {
        self.inner.set_visible(visible)
    }

    /// Deliver a raw Layer-1 [`SurfaceEvent`] directly to the hosted surface.
    pub fn deliver(&mut self, event: SurfaceEvent) -> &SurfaceFrameReport {
        self.inner.deliver(event)
    }

    /// Replay every [`UiEvent`] in `tape` deterministically.
    pub fn replay(&mut self, tape: &UiTape) {
        self.inner.replay(tape);
    }

    /// Pump `SurfaceEvent::Tick` while `last_wake() == WakeRequest::NextFrame` up to `max_ticks`.
    pub fn settle(&mut self, max_ticks: usize, dt_secs: f32) -> WakeRequest {
        self.inner.settle(max_ticks, dt_secs)
    }

    /// Sweep all 12 curated [`THEME_PRESETS`] across every logical `(width, height)` viewport in
    /// `viewports`, auditing every rendered frame (including overlay modals if open), and restore
    /// the original theme and logical viewport size afterwards.
    ///
    /// If `viewports` is empty, sweeps all 12 themes at the current logical viewport size.
    pub fn sweep_all_themes(&mut self, viewports: &[(f32, f32)]) {
        let orig_size = self.inner.env.metrics.logical_size;
        let orig_theme = self.inner.env.theme.clone();
        let orig_desktop = self.inner.env.desktop_theme_name.clone();
        let orig_pref = self.inner.env.theme_pref.clone();

        let sizes: Vec<(f32, f32)> = if viewports.is_empty() {
            vec![orig_size]
        } else {
            viewports.to_vec()
        };
        let active_patch = match &orig_pref {
            ThemePreference::FollowWithPatch { patch } => Some(patch.clone()),
            _ => None,
        };

        for spec in THEME_PRESETS {
            let base = DesktopThemeBase::from_preset_name(spec.name)
                .unwrap_or_else(DesktopThemeBase::builtin_dark);
            let pref = match &active_patch {
                Some(patch) => ThemePreference::FollowWithPatch {
                    patch: patch.clone(),
                },
                None => ThemePreference::FollowDesktop,
            };
            let mut ts = ThemeState::from_desktop_and_pref(base, pref.clone());
            let _ = ts.set_char_aspect(self.inner.env.font.mono_char_aspect);
            let _ = self.inner.set_theme(ts.resolved().clone(), spec.name, pref);

            for &(w, h) in &sizes {
                self.inner.step_ui_event(&UiEvent::Resize {
                    width: w,
                    height: h,
                });
            }
        }

        // Restore original theme and viewport size cleanly.
        let _ = self.inner.set_theme(orig_theme, orig_desktop, orig_pref);
        self.inner.step_ui_event(&UiEvent::Resize {
            width: orig_size.0,
            height: orig_size.1,
        });
    }

    /// Assert that every recorded frame passed `validate_surface_frame`, was render-idempotent,
    /// and emitted zero audit warnings on both `main` and `overlay`.
    pub fn assert_clean(&self) {
        self.inner.assert_clean();
    }

    /// Assert the surface currently demands strict 0 Hz idle ([`WakeRequest::Idle`]).
    pub fn assert_idle(&self) {
        self.inner.assert_idle();
    }

    /// Deliver `Focus { focused: false }` and assert strict 0 Hz idle.
    pub fn assert_zero_hz_on_unfocus(&mut self) {
        self.inner.assert_zero_hz_on_unfocus();
    }

    /// Detach the hosted surface cleanly (`AppSurface::on_detach`).
    pub fn detach(&mut self) {
        self.inner.detach();
    }
}

#[cfg(test)]
mod tests {
    use glyph_ui::kit::{
        z, BuiltFrame, ButtonTone, Canvas, FrameCtx, HostCtx, KeyInput, KeyOutcome,
    };
    use glyph_ui::{Color, ThemePatch, ThemePreference};

    use super::*;

    struct MiniApp {
        clicks: usize,
        worker_msgs: Vec<String>,
        focused: bool,
    }

    impl MiniApp {
        fn new() -> Self {
            Self {
                clicks: 0,
                worker_msgs: Vec::new(),
                focused: true,
            }
        }
    }

    impl GlyphApp for MiniApp {
        type Event = String;
        type Layout = ();

        fn title(&self) -> &str {
            "Mini Test App"
        }

        fn app_id(&self) -> &str {
            "mini-test-app"
        }

        fn default_theme_preference(&self) -> ThemePreference {
            ThemePreference::FollowWithPatch {
                patch: ThemePatch::accent(Color::rgb_hex(0x34d399, 1.0)),
            }
        }

        fn on_worker_event(&mut self, event: String, _host: &mut HostCtx<String>) -> bool {
            self.worker_msgs.push(event);
            true
        }

        fn on_click(
            &mut self,
            hit_id: &str,
            _multi_mod: bool,
            _is_double: bool,
            _host: &mut HostCtx<String>,
        ) -> bool {
            if hit_id == "btn:inc" {
                self.clicks += 1;
                return true;
            }
            false
        }

        fn on_key(&mut self, _key: &KeyInput, _host: &mut HostCtx<String>) -> KeyOutcome {
            KeyOutcome::Ignored
        }

        fn on_focus(&mut self, focused: bool, _host: &mut HostCtx<String>) -> bool {
            self.focused = focused;
            true
        }

        fn build_frame(&self, ctx: &FrameCtx<'_>) -> BuiltFrame<()> {
            let mut c = Canvas::from_ctx(ctx);
            c.flat(
                [0.0, 0.0, ctx.viewport.0, ctx.viewport.1],
                Color(ctx.clear_color),
                0.0,
                z::BG,
            );
            let card = c.card(
                [16.0, 16.0, ctx.viewport.0 - 32.0, 96.0],
                Some("MINI"),
                None,
            );
            let label = format!("Clicks: {} · Msgs: {}", self.clicks, self.worker_msgs.len());
            c.button(
                [card[0] + 12.0, card[1] + 12.0, 220.0, 32.0],
                Some("btn:inc"),
                &label,
                ButtonTone::Solid(ctx.theme.accent),
                false,
            );
            BuiltFrame {
                main: c.finish(),
                modal: None,
                layout: (),
            }
        }
    }

    #[test]
    fn harness_replays_injects_workers_focus_and_sweeps_all_12_themes() {
        let mut h = AppTestHarness::new(MiniApp::new(), (640.0, 400.0))
            .with_size((720.0, 480.0))
            .with_contrast_audit();

        let _ = h.inject_worker_event("ready".to_owned());
        assert_eq!(h.app().worker_msgs, vec!["ready"]);

        let mut tape = UiTape::new();
        tape.click(100.0, 74.0);
        h.replay(&tape);
        assert_eq!(h.app().clicks, 1);

        let _ = h.set_focused(false);
        assert!(!h.app().focused);
        h.assert_idle();
        let _ = h.set_focused(true);
        assert!(h.app().focused);

        let orig_size = h.inner().env.metrics.logical_size;
        let orig_theme_name = h.inner().env.theme.preset_name.clone();
        h.sweep_all_themes(&[(500.0, 360.0), (960.0, 640.0)]);
        assert!(h.reports().len() >= 12 * 2);
        assert_eq!(h.inner().env.metrics.logical_size, orig_size);
        assert_eq!(h.inner().env.theme.preset_name, orig_theme_name);
        h.assert_clean();
        h.detach();
    }
}
