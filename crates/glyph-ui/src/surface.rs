//! Layer 1 pure display-server-agnostic UI surface contract (`AppSurface`).
//!
//! Defines the object-safe [`AppSurface`] trait, [`SurfaceEvent`], [`SurfaceEnv`],
//! [`SurfaceAction`], [`SurfaceFrame`], [`WakeHandle`], and orthogonal opt-in
//! [`CapabilityRequest`] / [`GrantedCapabilities`] records shared across standalone desktop hosts,
//! embedded Stage panes, hot-reloaded `cdylib` plugins, and remote vector UI streams.
//!
//! **Invariants:** zero `winit`, zero `wgpu`, and zero `std::time::Instant`. All timing enters via
//! host-supplied `dt_secs: f32` and monotonic `timestamp_ms: u64`.

use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

pub use crate::draw::{
    CustomBlendMode, CustomPassOrder, CustomShaderDef, ScrollViewportMeta, ShaderId, UiCustomPass,
    UiDrawList, UiTextFx,
};
use crate::plugin_wire::{MAX_CUSTOM_PASSES_PER_FRAME, MAX_PLUGIN_CLIPS};
use crate::text_measure::{MAX_FONT_WEIGHT, MIN_FONT_WEIGHT};
pub use crate::theme::ResolvedTheme;
use crate::theme::{ThemePreference, DEFAULT_UI_CHAR_ASPECT, THEME_PRESETS};

/// Single-method wakeup sink provided by any host (`winit` event loop proxy, Stage wakeup
/// callback, remote writer condvar/eventfd, C-ABI `HostWakeFn`, or headless test counter).
pub trait WakeSink: Send + Sync + 'static {
    fn wake(&self);
}

struct NoopWakeSink;
impl WakeSink for NoopWakeSink {
    fn wake(&self) {}
}

/// Cloneable, thread-safe wakeup handle passed to [`AppSurface::on_attach`].
#[derive(Clone)]
pub struct WakeHandle(Arc<dyn WakeSink>);

impl WakeHandle {
    /// Wrap a [`WakeSink`] in a [`WakeHandle`].
    #[must_use]
    pub fn new(sink: impl WakeSink) -> Self {
        Self(Arc::new(sink))
    }

    /// Construct a no-op [`WakeHandle`] for passive surfaces and tests.
    #[must_use]
    pub fn noop() -> Self {
        Self::new(NoopWakeSink)
    }

    /// Signal the host to deliver [`SurfaceEvent::Wake`] on the UI thread.
    pub fn wake(&self) {
        self.0.wake();
    }
}

impl fmt::Debug for WakeHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WakeHandle(..)")
    }
}

/// Canonical keyboard modifiers shared by Layer 1 (`surface`) and Layer 3 (`kit`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KeyMods {
    #[serde(default)]
    pub shift: bool,
    #[serde(default)]
    pub ctrl: bool,
    #[serde(default)]
    pub alt: bool,
    #[serde(default)]
    pub super_key: bool,
}

impl KeyMods {
    /// True for Ctrl on Linux/Windows or Super (Cmd) on macOS.
    #[inline]
    #[must_use]
    pub const fn primary(self) -> bool {
        self.ctrl || self.super_key
    }

    /// Decode `glyph-port` modifier bitflags (`1 = Shift`, `2 = Ctrl`, `4 = Alt`, `8 = Super`).
    #[inline]
    #[must_use]
    pub const fn from_bits(bits: u8) -> Self {
        Self {
            shift: (bits & 1) != 0,
            ctrl: (bits & 2) != 0,
            alt: (bits & 4) != 0,
            super_key: (bits & 8) != 0,
        }
    }

    /// Encode as `glyph-port` modifier bitflags (`1 = Shift`, `2 = Ctrl`, `4 = Alt`, `8 = Super`).
    #[inline]
    #[must_use]
    pub const fn to_bits(self) -> u8 {
        (self.shift as u8)
            | ((self.ctrl as u8) << 1)
            | ((self.alt as u8) << 2)
            | ((self.super_key as u8) << 3)
    }
}

/// Static identity and capability request declared once by an [`AppSurface`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SurfaceDescriptor {
    /// Stable dot/hyphen ID (Wayland `app_id`, X11 `WM_CLASS`, per-app config stem, remote ID).
    pub app_id: String,
    pub title: String,
    /// Preferred initial logical `(width, height)` for standalone windows.
    pub initial_size: (u32, u32),
    /// Minimum logical `(width, height)`.
    pub min_size: (f32, f32),
    pub takes_key_focus: bool,
    /// Compiled-in theme identity default (resolved by host against desktop base truth).
    #[serde(default)]
    pub default_theme: ThemePreference,
    /// Explicit opt-in capability requests (host grants subset in [`SurfaceEnv::caps`]).
    #[serde(default)]
    pub capabilities: CapabilityRequest,
}

/// Logical and physical viewport geometry for a surface.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SurfaceMetrics {
    /// Current surface-local viewport in logical pixels (`1.0..=16_384.0`).
    pub logical_size: (f32, f32),
    /// Display scale factor (`physical_px / logical_px`, e.g. `1.0`, `1.5`, `2.0`).
    pub scale_factor: f32,
    /// Physical backing pixel dimensions (informational, e.g. for hairline snapping).
    pub physical_px: (u32, u32),
}

impl Default for SurfaceMetrics {
    fn default() -> Self {
        Self::new(800.0, 600.0, 1.0)
    }
}

impl SurfaceMetrics {
    /// Construct sanitized metrics from logical dimensions and display scale factor.
    #[must_use]
    pub fn new(logical_w: f32, logical_h: f32, scale_factor: f32) -> Self {
        let lw = if logical_w.is_finite() && logical_w > 0.0 {
            logical_w
        } else {
            1.0
        };
        let lh = if logical_h.is_finite() && logical_h > 0.0 {
            logical_h
        } else {
            1.0
        };
        let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };
        Self {
            logical_size: (lw, lh),
            scale_factor: scale,
            physical_px: (
                (lw * scale).round().max(1.0) as u32,
                (lh * scale).round().max(1.0) as u32,
            ),
        }
    }
}

/// Host-authoritative font metrics so local and remote producers lay out text identically.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FontMetricsSnapshot {
    /// Monotonic generation echoed in `UiFrameHeader::metrics_gen` (`0` = unspecified).
    pub metrics_gen: u32,
    /// Exact monospace column advance / `font_px` (from compositor font metrics).
    pub mono_char_aspect: f32,
    /// Effective base UI font size in logical px.
    pub base_font_px: f32,
    /// Default line-height multiplier (`line_height / font_px`, e.g. `1.35`).
    pub line_height_ratio: f32,
    /// Ascent ratio (`ascent / font_px`) for baseline / caret positioning.
    pub ascent_ratio: f32,
    /// Whether host supports proportional sans-serif rendering (remote v1 uses `max_width` +
    /// `ellipsize: true`).
    pub proportional_available: bool,
    /// Discrete OpenType `wght` tiers (e.g. `[400, 600, 700]` on cached-atlas hosts; empty =
    /// continuous `100..=900`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quantized_weights: Vec<u16>,
}

impl Default for FontMetricsSnapshot {
    fn default() -> Self {
        Self {
            metrics_gen: 1,
            mono_char_aspect: DEFAULT_UI_CHAR_ASPECT,
            base_font_px: 13.0,
            line_height_ratio: 1.35,
            ascent_ratio: 0.80,
            proportional_available: false,
            quantized_weights: Vec::new(),
        }
    }
}

impl FontMetricsSnapshot {
    /// Snap an OpenType `wght` coordinate to the nearest supported tier in
    /// [`Self::quantized_weights`] when non-empty, or clamp to `100..=900` when continuous.
    #[must_use]
    pub fn snap_weight(&self, weight: u16) -> u16 {
        let clamped = weight.clamp(MIN_FONT_WEIGHT, MAX_FONT_WEIGHT);
        if self.quantized_weights.is_empty() {
            return clamped;
        }
        self.quantized_weights
            .iter()
            .copied()
            .min_by_key(|&tier| (tier.abs_diff(clamped), tier))
            .unwrap_or(clamped)
    }
}

/// Target display color space reported in [`DisplayCapabilities`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceColorSpace {
    #[default]
    Srgb,
    DisplayP3,
    GrayscaleEink,
}

/// Bitflag constants for [`DisplayCapabilities::input_modes`].
pub mod input_mode_flags {
    pub const POINTER: u16 = 1 << 0;
    pub const KEYBOARD: u16 = 1 << 1;
    pub const TOUCH: u16 = 1 << 2;
    pub const HOVER: u16 = 1 << 3;
    pub const IME: u16 = 1 << 4;
}

/// Physical/presentation properties of the display host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayCapabilities {
    /// Negotiated presentation pace ceiling in Hz (`1..=1000`).
    pub max_fps: u16,
    pub color_space: SurfaceColorSpace,
    /// Bitmask: `1=Pointer, 2=Keyboard, 4=Touch, 8=Hover, 16=Ime` (see [`input_mode_flags`]).
    pub input_modes: u16,
    /// True on e-ink / power-saver / accessibility: snap transitions and avoid continuous ticks.
    pub prefers_reduced_motion: bool,
}

impl Default for DisplayCapabilities {
    fn default() -> Self {
        Self {
            max_fps: 60,
            color_space: SurfaceColorSpace::Srgb,
            input_modes: input_mode_flags::POINTER
                | input_mode_flags::KEYBOARD
                | input_mode_flags::HOVER
                | input_mode_flags::IME,
            prefers_reduced_motion: false,
        }
    }
}

/// Opt-in sandboxed custom WGSL fragment shader capability (Stage 4d).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShaderCapability {
    /// True only when requested AND allowed by host GPU + security policy.
    pub supported: bool,
    /// Max concurrently registered custom fragment shaders (`0..=4`).
    pub max_shaders: u8,
    /// Max [`UiCustomPass`] entries evaluated per frame (`0..=8`).
    pub max_passes_per_frame: u8,
}

/// Opt-in paint-only per-run [`UiTextFx`] capability (Stage 4a).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextFxCapability {
    /// Host supports paint-only per-run `UiTextFx` (`dilate_px`, `softness`, `gamma`, `offset_px`).
    pub supported: bool,
    /// True when per-frame `UiTextFx` updates are cheap; false on cached/e-ink hosts.
    pub animated: bool,
}

/// Rendering capabilities granted by the display host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderCapabilities {
    pub color_emoji: bool,
    pub proportional_text: bool,
    pub shadows: bool,
    /// Max `UiClipRegion` count honored (`<= MAX_PLUGIN_CLIPS`).
    pub max_clips: u16,
    /// True when host supports Tier-2 [`ScrollViewportMeta`] local scroll physics.
    pub local_scroll_physics: bool,
    pub custom_shader: ShaderCapability,
    pub text_fx: TextFxCapability,
}

impl Default for RenderCapabilities {
    fn default() -> Self {
        Self {
            color_emoji: true,
            proportional_text: false,
            shadows: true,
            max_clips: MAX_PLUGIN_CLIPS as u16,
            local_scroll_physics: false,
            custom_shader: ShaderCapability::default(),
            text_fx: TextFxCapability::default(),
        }
    }
}

/// Narrow opt-in service bitflags (never filesystem, network, or process execution).
pub mod service_flags {
    /// Gesture-gated clipboard write (`SurfaceAction::CopyClipboard`).
    pub const CLIPBOARD_WRITE: u32 = 1 << 0;
    /// Gesture-gated URI open with scheme allowlist (`SurfaceAction::OpenUri`).
    pub const OPEN_URI: u32 = 1 << 1;
    /// Report caret rect for OS IME candidate windows (`SurfaceAction::SetImeCursorArea`).
    pub const IME_CURSOR_AREA: u32 = 1 << 2;
    /// Request pointer cursor icon changes (`SurfaceAction::SetCursor`).
    pub const CURSOR_ICON: u32 = 1 << 3;
    /// Opt-in for continuous intra-box coordinates (sliders, tooltips, text-area I-beam),
    /// coalesced to `<= 1` `PointerMove` per `pace_hz`. Default (`0`) sends hover-boundary + drag
    /// only.
    pub const RAW_POINTER_MOTION: u32 = 1 << 4;
}

/// Explicit opt-in capabilities declared in [`SurfaceDescriptor::capabilities`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityRequest {
    /// Requested custom shader slots (`0` for standard UI apps; clamped to `0..=4`).
    #[serde(default)]
    pub custom_shaders: u8,
    #[serde(default)]
    pub text_fx: bool,
    #[serde(default)]
    pub local_scroll_physics: bool,
    /// Requested [`service_flags`] bitmask.
    #[serde(default)]
    pub services: u32,
}

/// Orthogonal capabilities actually granted by the host (subset of [`CapabilityRequest`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantedCapabilities {
    pub display: DisplayCapabilities,
    pub render: RenderCapabilities,
    /// Intersection of [`CapabilityRequest::services`] and host policy.
    pub services: u32,
}

impl GrantedCapabilities {
    /// Compute granted capabilities for a local desktop host from an explicit
    /// [`CapabilityRequest`], keeping every unrequested optional capability disabled.
    #[must_use]
    pub fn local_desktop(req: &CapabilityRequest) -> Self {
        let custom_shaders = req.custom_shaders.min(4);
        let all_services = service_flags::CLIPBOARD_WRITE
            | service_flags::OPEN_URI
            | service_flags::IME_CURSOR_AREA
            | service_flags::CURSOR_ICON
            | service_flags::RAW_POINTER_MOTION;
        Self {
            display: DisplayCapabilities::default(),
            render: RenderCapabilities {
                color_emoji: true,
                proportional_text: false,
                shadows: true,
                max_clips: MAX_PLUGIN_CLIPS as u16,
                local_scroll_physics: req.local_scroll_physics,
                custom_shader: ShaderCapability {
                    supported: custom_shaders > 0,
                    max_shaders: custom_shaders,
                    max_passes_per_frame: if custom_shaders > 0 {
                        MAX_CUSTOM_PASSES_PER_FRAME as u8
                    } else {
                        0
                    },
                },
                text_fx: TextFxCapability {
                    supported: req.text_fx,
                    animated: req.text_fx,
                },
            },
            services: req.services & all_services,
        }
    }
}

/// Immutable plain-data host snapshot passed to [`AppSurface`] (serializable for `cdylib`/remote).
///
/// Contains zero host handles, zero I/O, and zero service locators.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SurfaceEnv {
    pub metrics: SurfaceMetrics,
    pub font: FontMetricsSnapshot,
    pub caps: GrantedCapabilities,
    pub theme: ResolvedTheme,
    pub desktop_theme_name: String,
    pub theme_pref: ThemePreference,
    pub focused: bool,
    pub visible: bool,
}

impl Default for SurfaceEnv {
    fn default() -> Self {
        Self {
            metrics: SurfaceMetrics::default(),
            font: FontMetricsSnapshot::default(),
            caps: GrantedCapabilities::default(),
            theme: ResolvedTheme::builtin_dark(),
            desktop_theme_name: THEME_PRESETS[0].name.to_owned(),
            theme_pref: ThemePreference::FollowDesktop,
            focused: true,
            visible: true,
        }
    }
}

/// Power-aware wakeup demand returned by [`AppSurface::on_event`] and [`AppSurface::render`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum WakeRequest {
    /// Strict 0 Hz idle (`ControlFlow::Wait`).
    #[default]
    Idle,
    /// One-shot timer clamped by host to `1..=60_000` ms (`ControlFlow::WaitUntil`).
    AfterMs { ms: u32 },
    /// Negotiated `pace_hz` while visible (snapped if `prefers_reduced_motion`).
    NextFrame,
}

/// Cursor icon requested via [`SurfaceAction::SetCursor`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorIcon {
    #[default]
    Default,
    Pointer,
    Text,
    ResizeEw,
    ResizeNs,
    Grab,
    Grabbing,
}

/// Narrow, pure-data host requests returned in [`SurfaceStep::actions`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
#[expect(
    clippy::large_enum_variant,
    reason = "SurfaceStep::actions is empty on the common path and keeps the exact PROTOCOL.md API without forcing Box::new on callers"
)]
pub enum SurfaceAction {
    SetTitle {
        title: String,
    },
    SetUrgent {
        urgent: bool,
    },
    SetCursor {
        icon: CursorIcon,
    },
    SetImeCursorArea {
        rect: [f32; 4],
    },
    /// Gesture-gated; max 32 KiB UTF-8 inline, `<= 1` per control packet.
    CopyClipboard {
        text: String,
        #[serde(default)]
        primary: bool,
    },
    /// Gesture-gated + scheme allowlist (`https://`, `http://`, `file://`; max 2048 B).
    OpenUri {
        uri: String,
    },
    /// User changed theme preference (e.g. in SettingsModal); host persists/resolves and pushes
    /// `ThemeUpdate`.
    SetThemePreference {
        pref: ThemePreference,
    },
    /// User toggled unfocused background-poller pause (e.g. in SettingsModal); host persists
    /// per-app preference when not in fixture mode.
    SetPauseWhenUnfocused {
        pause: bool,
    },
    /// Stage 4d opt-in WGSL fragment shader registration (only if `custom_shader.supported`).
    RegisterShader(CustomShaderDef),
    UnregisterShader {
        id: ShaderId,
    },
    RequestClose,
}

/// Result of handling one event or attach step on an [`AppSurface`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SurfaceStep {
    /// True when visual output changed and the host should invoke [`AppSurface::render`].
    pub dirty: bool,
    pub wake: WakeRequest,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<SurfaceAction>,
}

/// Rendered frame emitted by [`AppSurface::render`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SurfaceFrame {
    /// Primary layer (logical size == `env.metrics.logical_size`).
    pub main: UiDrawList,
    /// Modal/popover layer strictly above `main`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay: Option<UiDrawList>,
    /// Optional sRGB background clear (`None` defaults to `env.theme.clear_color`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clear_color: Option<[f32; 4]>,
    #[serde(default)]
    pub wake: WakeRequest,
}

impl SurfaceFrame {
    /// Hit-test surface-local `(x, y)` respecting modal capture: checks [`Self::overlay`] when
    /// present, otherwise [`Self::main`].
    #[must_use]
    pub fn hit_test(&self, x: f32, y: f32) -> Option<&str> {
        self.overlay
            .as_ref()
            .map_or_else(|| self.main.hit_test(x, y), |ov| ov.hit_test(x, y))
    }
}

/// Mouse / pointer button identifier for [`SurfaceEvent::PointerButton`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceButton {
    Left,
    Right,
    Middle,
    Other(u16),
}

/// Scroll delta units for [`SurfaceEvent::Scroll`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceScrollUnit {
    #[default]
    Lines,
    Pixels,
}

/// Display-server-agnostic event delivered to [`AppSurface::on_event`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SurfaceEvent {
    Configure {
        serial: u64,
    },
    FontMetricsChanged,
    ThemeChanged,
    Focus {
        focused: bool,
    },
    Visibility {
        visible: bool,
    },
    PointerMove {
        x: f32,
        y: f32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hit_id: Option<String>,
        #[serde(default)]
        frame_seq: u32,
        #[serde(default)]
        mods: KeyMods,
    },
    PointerLeave,
    PointerButton {
        button: SurfaceButton,
        pressed: bool,
        x: f32,
        y: f32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hit_id: Option<String>,
        /// `1` = single, `2` = double, `3` = triple; `0` on release.
        #[serde(default)]
        click_count: u8,
        #[serde(default)]
        frame_seq: u32,
        #[serde(default)]
        mods: KeyMods,
    },
    /// `+dy` ALWAYS scrolls downward through content. `timestamp_ms` is monotonic host ms
    /// (live wall-clock ms or `UiTape` virtual ms) for deterministic rapid-flick acceleration.
    Scroll {
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
        #[serde(default)]
        unit: SurfaceScrollUnit,
        #[serde(default)]
        timestamp_ms: u64,
        #[serde(default)]
        mods: KeyMods,
    },
    /// Tier-2 host-accelerated scroll viewport reconciliation.
    ScrollSync {
        scroll_id: u32,
        offset: [f32; 2],
        settling: bool,
    },
    /// W3C `KeyboardEvent.key`/`code` strings; `text` is direct per-keystroke char (incl.
    /// AltGr/Option).
    Key {
        key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        pressed: bool,
        #[serde(default)]
        repeat: bool,
        #[serde(default)]
        mods: KeyMods,
    },
    /// Committed OS IME string (distinct from `Key::text`; inline cap 32 KiB UTF-8).
    ImeCommit {
        text: String,
    },
    /// Host-mediated clipboard paste (inline cap 32 KiB UTF-8).
    Paste {
        text: String,
    },
    /// Host animation or `AfterMs` timer tick (strictly finite `dt_secs > 0.0`).
    Tick {
        dt_secs: f32,
    },
    /// App-owned worker thread signaled [`WakeHandle::wake`].
    Wake,
    /// Host reply (or device-loss invalidation) for [`SurfaceAction::RegisterShader`].
    ShaderStatus {
        id: ShaderId,
        ok: bool,
        #[serde(default)]
        error: Option<String>,
    },
    CloseRequested,
}

/// Core object-safe display-server-agnostic UI surface trait.
pub trait AppSurface: Send {
    fn describe(&self) -> SurfaceDescriptor;

    fn on_attach(&mut self, env: &SurfaceEnv, wake: WakeHandle) -> SurfaceStep {
        let _ = (env, wake);
        SurfaceStep {
            dirty: true,
            ..SurfaceStep::default()
        }
    }

    fn on_event(&mut self, event: SurfaceEvent, env: &SurfaceEnv) -> SurfaceStep;

    /// `&mut self` synchronizes derived layout caches (e.g. `ScrollState` bounds) without a
    /// separate hook; MUST be idempotent if called twice without intervening events.
    fn render(&mut self, env: &SurfaceEnv) -> SurfaceFrame;

    /// MUST join/stop any worker threads holding [`WakeHandle`] before returning (C-ABI unload
    /// safety).
    fn on_detach(&mut self) {}
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::draw::UiHitBox;
    use crate::theme::{Color, ThemePatch};

    struct CountingWake(Arc<AtomicUsize>);
    impl WakeSink for CountingWake {
        fn wake(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct DummySurface;
    impl AppSurface for DummySurface {
        fn describe(&self) -> SurfaceDescriptor {
            SurfaceDescriptor {
                app_id: "org.glyph.dummy".into(),
                title: "Dummy".into(),
                initial_size: (640, 480),
                min_size: (320.0, 240.0),
                takes_key_focus: true,
                default_theme: ThemePreference::FollowDesktop,
                capabilities: CapabilityRequest::default(),
            }
        }

        fn on_event(&mut self, _event: SurfaceEvent, _env: &SurfaceEnv) -> SurfaceStep {
            SurfaceStep::default()
        }

        fn render(&mut self, env: &SurfaceEnv) -> SurfaceFrame {
            SurfaceFrame {
                main: UiDrawList::new(env.metrics.logical_size.0, env.metrics.logical_size.1),
                ..SurfaceFrame::default()
            }
        }
    }

    #[test]
    fn app_surface_is_object_safe_and_wake_handle_signals() {
        let count = Arc::new(AtomicUsize::new(0));
        let handle = WakeHandle::new(CountingWake(Arc::clone(&count)));
        let handle2 = handle.clone();
        handle.wake();
        handle2.wake();
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert_eq!(format!("{handle:?}"), "WakeHandle(..)");

        let mut boxed: Box<dyn AppSurface> = Box::new(DummySurface);
        let env = SurfaceEnv::default();
        let step = boxed.on_attach(&env, handle);
        assert!(step.dirty);
        let frame = boxed.render(&env);
        assert_eq!(frame.main.size, (800.0, 600.0));
        boxed.on_detach();
    }

    #[test]
    fn key_mods_primary_and_bitflag_round_trip() {
        for bits in 0u8..16 {
            let m = KeyMods::from_bits(bits);
            assert_eq!(m.to_bits(), bits);
            assert_eq!(m.primary(), m.ctrl || m.super_key);
        }
    }

    #[test]
    fn capabilities_opt_in_only_and_weight_snapping() {
        let empty = CapabilityRequest::default();
        let granted = GrantedCapabilities::local_desktop(&empty);
        assert!(!granted.render.custom_shader.supported);
        assert_eq!(granted.render.custom_shader.max_shaders, 0);
        assert!(!granted.render.text_fx.supported);
        assert!(!granted.render.local_scroll_physics);
        assert_eq!(granted.services, 0);

        let full = CapabilityRequest {
            custom_shaders: 99,
            text_fx: true,
            local_scroll_physics: true,
            services: service_flags::CLIPBOARD_WRITE
                | service_flags::RAW_POINTER_MOTION
                | (1 << 30),
        };
        let granted_full = GrantedCapabilities::local_desktop(&full);
        assert!(granted_full.render.custom_shader.supported);
        assert_eq!(granted_full.render.custom_shader.max_shaders, 4);
        assert_eq!(granted_full.render.custom_shader.max_passes_per_frame, 8);
        assert!(granted_full.render.text_fx.supported);
        assert!(granted_full.render.text_fx.animated);
        assert!(granted_full.render.local_scroll_physics);
        assert_eq!(
            granted_full.services,
            service_flags::CLIPBOARD_WRITE | service_flags::RAW_POINTER_MOTION
        );

        let fm = FontMetricsSnapshot {
            quantized_weights: vec![400, 600, 700],
            ..FontMetricsSnapshot::default()
        };
        assert_eq!(fm.snap_weight(350), 400);
        assert_eq!(fm.snap_weight(520), 600);
        assert_eq!(fm.snap_weight(650), 600);
        assert_eq!(fm.snap_weight(800), 700);
        let cont = FontMetricsSnapshot::default();
        assert_eq!(cont.snap_weight(55), 100);
        assert_eq!(cont.snap_weight(525), 525);
        assert_eq!(cont.snap_weight(999), 900);
    }

    #[test]
    fn surface_types_round_trip_through_json() {
        let env = SurfaceEnv {
            theme_pref: ThemePreference::FollowWithPatch {
                patch: ThemePatch::accent(Color::rgb_hex(0x34d399, 1.0)),
            },
            ..SurfaceEnv::default()
        };
        let env_json = serde_json::to_string(&env).unwrap();
        let env_back: SurfaceEnv = serde_json::from_str(&env_json).unwrap();
        assert_eq!(env_back, env);

        let events = vec![
            SurfaceEvent::Configure { serial: 42 },
            SurfaceEvent::FontMetricsChanged,
            SurfaceEvent::ThemeChanged,
            SurfaceEvent::Focus { focused: false },
            SurfaceEvent::Visibility { visible: true },
            SurfaceEvent::PointerMove {
                x: 12.5,
                y: 24.0,
                hit_id: Some("btn:ok".into()),
                frame_seq: 3,
                mods: KeyMods::from_bits(3),
            },
            SurfaceEvent::PointerLeave,
            SurfaceEvent::PointerButton {
                button: SurfaceButton::Left,
                pressed: true,
                x: 12.5,
                y: 24.0,
                hit_id: Some("btn:ok".into()),
                click_count: 2,
                frame_seq: 3,
                mods: KeyMods::default(),
            },
            SurfaceEvent::Scroll {
                x: 10.0,
                y: 20.0,
                dx: 0.0,
                dy: 3.0,
                unit: SurfaceScrollUnit::Lines,
                timestamp_ms: 1234,
                mods: KeyMods::default(),
            },
            SurfaceEvent::ScrollSync {
                scroll_id: 7,
                offset: [0.0, 120.0],
                settling: false,
            },
            SurfaceEvent::Key {
                key: "a".into(),
                code: Some("KeyA".into()),
                text: Some("a".into()),
                pressed: true,
                repeat: false,
                mods: KeyMods::default(),
            },
            SurfaceEvent::ImeCommit {
                text: "漢字".into(),
            },
            SurfaceEvent::Paste {
                text: "hello".into(),
            },
            SurfaceEvent::Tick { dt_secs: 0.016 },
            SurfaceEvent::Wake,
            SurfaceEvent::ShaderStatus {
                id: ShaderId(1),
                ok: true,
                error: None,
            },
            SurfaceEvent::CloseRequested,
        ];
        for ev in events {
            let s = serde_json::to_string(&ev).unwrap();
            let back: SurfaceEvent = serde_json::from_str(&s).unwrap();
            assert_eq!(back, ev);
        }

        let step = SurfaceStep {
            dirty: true,
            wake: WakeRequest::AfterMs { ms: 530 },
            actions: vec![
                SurfaceAction::SetTitle { title: "Hi".into() },
                SurfaceAction::SetCursor {
                    icon: CursorIcon::Pointer,
                },
                SurfaceAction::SetThemePreference {
                    pref: ThemePreference::Preset {
                        name: "nord".into(),
                        patch: None,
                    },
                },
                SurfaceAction::RegisterShader(CustomShaderDef {
                    id: ShaderId(1),
                    wgsl_body: "fn eval_custom(...) -> vec4<f32> { return vec4<f32>(1.0); }".into(),
                    blend: CustomBlendMode::Additive,
                }),
                SurfaceAction::UnregisterShader { id: ShaderId(1) },
                SurfaceAction::RequestClose,
            ],
        };
        let step_json = serde_json::to_string(&step).unwrap();
        let step_back: SurfaceStep = serde_json::from_str(&step_json).unwrap();
        assert_eq!(step_back, step);
    }

    #[test]
    fn surface_frame_hit_test_prefers_overlay_modal_capture() {
        let mut main = UiDrawList::new(400.0, 300.0);
        main.hit_boxes.push(UiHitBox {
            id: "main:btn".into(),
            rect: [0.0, 0.0, 400.0, 300.0],
        });
        let mut overlay = UiDrawList::new(400.0, 300.0);
        overlay.hit_boxes.push(UiHitBox {
            id: "modal:close".into(),
            rect: [100.0, 100.0, 80.0, 30.0],
        });

        let mut frame = SurfaceFrame {
            main,
            overlay: None,
            clear_color: None,
            wake: WakeRequest::Idle,
        };
        assert_eq!(frame.hit_test(10.0, 10.0), Some("main:btn"));

        frame.overlay = Some(overlay);
        assert_eq!(frame.hit_test(120.0, 110.0), Some("modal:close"));
        assert_eq!(frame.hit_test(10.0, 10.0), None);
    }
}
