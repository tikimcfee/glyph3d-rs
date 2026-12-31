//! Host-agnostic frame snapshot (`FrameCtx`) and emitted frame bundle (`BuiltFrame`).

use crate::draw::UiDrawList;
use crate::surface::{GrantedCapabilities, SurfaceEnv};
use crate::theme::{ThemePreference, ThemeTokens};

/// Complete pure UI frame emitted by a view builder: main workspace draw list, optional modal
/// overlay layer, and app-specific layout metrics (e.g. [`crate::kit::ScrollMetrics`]).
#[derive(Clone, Debug, PartialEq)]
pub struct BuiltFrame<L = ()> {
    pub main: UiDrawList,
    pub modal: Option<UiDrawList>,
    pub layout: L,
}

impl<L> BuiltFrame<L> {
    /// Hit-test surface-local `(x, y)` respecting modal capture: checks [`Self::modal`] when
    /// present, otherwise [`Self::main`].
    #[must_use]
    pub fn hit_test(&self, x: f32, y: f32) -> Option<&str> {
        self.modal
            .as_ref()
            .map_or_else(|| self.main.hit_test(x, y), |m| m.hit_test(x, y))
    }
}

/// Borrowed host/surface snapshot handed to `GlyphApp::build_frame` and [`crate::kit::Canvas`].
///
/// Pure plain data with zero `winit`, `wgpu`, or OS handle exposure.
#[derive(Clone, Copy, Debug)]
pub struct FrameCtx<'a> {
    pub viewport: (f32, f32),
    pub theme: &'a ThemeTokens,
    pub clear_color: [f32; 4],
    pub active_theme_name: &'a str,
    pub desktop_theme_name: &'a str,
    pub theme_pref: &'a ThemePreference,
    pub has_app_patch: bool,
    pub hovered: Option<&'a str>,
    pub focused: bool,
    /// Granted Layer-1 host capabilities (`Canvas` degrades `UiTextFx`, `UiCustomPass`,
    /// `ScrollViewportMeta`, and shadows cleanly when unsupported).
    pub caps: GrantedCapabilities,
    /// `Some(bool)` when the app manages unfocused-pause pollers; `None` hides the toggle row in
    /// [`crate::kit::SettingsModalView`].
    pub pause_when_unfocused: Option<bool>,
}

impl<'a> FrameCtx<'a> {
    /// Construct a [`FrameCtx`] directly from a Layer-1 [`SurfaceEnv`] plus transient hover and
    /// host-poller state.
    #[must_use]
    pub fn from_surface_env(
        env: &'a SurfaceEnv,
        hovered: Option<&'a str>,
        has_app_patch: bool,
        pause_when_unfocused: Option<bool>,
    ) -> Self {
        Self {
            viewport: env.metrics.logical_size,
            theme: &env.theme.tokens,
            clear_color: env.theme.clear_color,
            active_theme_name: &env.theme.preset_name,
            desktop_theme_name: &env.desktop_theme_name,
            theme_pref: &env.theme_pref,
            has_app_patch,
            hovered,
            focused: env.focused,
            caps: env.caps,
            pause_when_unfocused,
        }
    }
}
