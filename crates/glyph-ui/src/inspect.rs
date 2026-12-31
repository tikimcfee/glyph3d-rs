//! Deterministic headless UI replay tape and harness.
//!
//! Adapted from `anomalyco/blood` (`pkg/ui/inspect/tape.blood`, MIT License — see `NOTICE`): lets any pure
//! `glyph-ui` surface model be driven frame-by-frame across a serializable [`UiTape`] of resize,
//! pointer, scroll, keyboard, and timer events while running [`audit_draw_list`] on every emitted
//! [`UiDrawList`] without opening an OS window or GPU device.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::audit::{audit_draw_list, AuditConfig, AuditWarning};
use crate::draw::UiDrawList;
use crate::plugin_wire::validate_surface_frame;
use crate::surface::{
    AppSurface, FontMetricsSnapshot, GrantedCapabilities, KeyMods, SurfaceAction, SurfaceButton,
    SurfaceEnv, SurfaceEvent, SurfaceFrame, SurfaceMetrics, SurfaceScrollUnit, WakeHandle,
    WakeRequest, WakeSink,
};
use crate::theme::{DesktopThemeBase, ResolvedTheme, ThemePreference, ThemeState};

/// Pointer button identifier for [`UiEvent`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointerButton {
    Left,
    Right,
    Middle,
}

/// One deterministic headless input or timing step recorded on a [`UiTape`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UiEvent {
    Resize {
        width: f32,
        height: f32,
    },
    PointerMove {
        x: f32,
        y: f32,
    },
    PointerDown {
        x: f32,
        y: f32,
        button: PointerButton,
    },
    PointerUp {
        x: f32,
        y: f32,
        button: PointerButton,
    },
    Scroll {
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
    },
    Text {
        text: String,
    },
    Key {
        key: String,
        mods: u8,
    },
    Tick {
        dt_secs: f32,
    },
}

/// Serializable, replayable sequence of [`UiEvent`] steps for deterministic UI testing.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UiTape {
    pub events: Vec<UiEvent>,
}

impl UiTape {
    #[must_use]
    pub const fn new() -> Self {
        Self { events: Vec::new() }
    }

    pub fn push(&mut self, event: UiEvent) -> &mut Self {
        self.events.push(event);
        self
    }

    pub fn resize(&mut self, width: f32, height: f32) -> &mut Self {
        self.push(UiEvent::Resize { width, height })
    }

    pub fn move_to(&mut self, x: f32, y: f32) -> &mut Self {
        self.push(UiEvent::PointerMove { x, y })
    }

    /// Record a left-button press followed by a matching release at `(x, y)`.
    pub fn click(&mut self, x: f32, y: f32) -> &mut Self {
        self.push(UiEvent::PointerDown {
            x,
            y,
            button: PointerButton::Left,
        })
        .push(UiEvent::PointerUp {
            x,
            y,
            button: PointerButton::Left,
        })
    }

    pub fn scroll(&mut self, x: f32, y: f32, dx: f32, dy: f32) -> &mut Self {
        self.push(UiEvent::Scroll { x, y, dx, dy })
    }

    pub fn type_text(&mut self, text: impl Into<String>) -> &mut Self {
        self.push(UiEvent::Text { text: text.into() })
    }

    pub fn key(&mut self, key: impl Into<String>, mods: u8) -> &mut Self {
        self.push(UiEvent::Key {
            key: key.into(),
            mods,
        })
    }

    pub fn tick(&mut self, dt_secs: f32) -> &mut Self {
        self.push(UiEvent::Tick { dt_secs })
    }
}

/// Summary of one stepped frame produced by [`UiHarness`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FrameReport {
    pub step: usize,
    pub size: (f32, f32),
    pub rects: usize,
    pub texts: usize,
    pub hit_boxes: usize,
    pub clips: usize,
    pub top_hit: Option<String>,
    pub warnings: Vec<AuditWarning>,
}

/// Headless driver stepping a UI state machine over a [`UiTape`] and auditing every emitted
/// [`UiDrawList`].
pub struct UiHarness<S> {
    pub state: S,
    pub audit_config: AuditConfig,
    pub reports: Vec<FrameReport>,
    pub last_draw_list: Option<UiDrawList>,
    pointer: (f32, f32),
}

impl<S> UiHarness<S> {
    /// Construct a new headless harness around initial state `state`.
    #[must_use]
    pub fn new(state: S, audit_config: AuditConfig) -> Self {
        Self {
            state,
            audit_config,
            reports: Vec::new(),
            last_draw_list: None,
            pointer: (0.0, 0.0),
        }
    }

    /// Step a single [`UiEvent`] through `step_fn`, audit the returned [`UiDrawList`], and record
    /// a [`FrameReport`].
    pub fn step_event<F>(&mut self, event: &UiEvent, mut step_fn: F) -> &FrameReport
    where
        F: FnMut(&mut S, &UiEvent, Option<&UiDrawList>) -> UiDrawList,
    {
        match *event {
            UiEvent::PointerMove { x, y }
            | UiEvent::PointerDown { x, y, .. }
            | UiEvent::PointerUp { x, y, .. }
            | UiEvent::Scroll { x, y, .. } => {
                self.pointer = (x, y);
            }
            UiEvent::Resize { .. }
            | UiEvent::Text { .. }
            | UiEvent::Key { .. }
            | UiEvent::Tick { .. } => {}
        }

        let dl = step_fn(&mut self.state, event, self.last_draw_list.as_ref());
        let mut warnings = Vec::new();
        audit_draw_list(&dl, &self.audit_config, &mut warnings);
        let top_hit = dl
            .hit_test(self.pointer.0, self.pointer.1)
            .map(str::to_owned);
        let report = FrameReport {
            step: self.reports.len(),
            size: dl.size,
            rects: dl.rects.len(),
            texts: dl.texts.len(),
            hit_boxes: dl.hit_boxes.len(),
            clips: dl.clips.len(),
            top_hit,
            warnings,
        };
        self.last_draw_list = Some(dl);
        self.reports.push(report);
        self.reports.last().expect("just pushed")
    }

    /// Replay every event on `tape` in order through `step_fn`.
    pub fn replay<F>(&mut self, tape: &UiTape, mut step_fn: F)
    where
        F: FnMut(&mut S, &UiEvent, Option<&UiDrawList>) -> UiDrawList,
    {
        for ev in &tape.events {
            self.step_event(ev, &mut step_fn);
        }
    }

    /// Total number of [`AuditWarning`]s collected across all replayed frames.
    #[must_use]
    pub fn total_warnings(&self) -> usize {
        self.reports.iter().map(|r| r.warnings.len()).sum()
    }
}

/// Summary of one rendered frame checked by [`SurfaceTestHarness`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SurfaceFrameReport {
    pub step: usize,
    pub frame_seq: u32,
    pub size: (f32, f32),
    pub main_rects: usize,
    pub main_texts: usize,
    pub overlay_rects: usize,
    pub overlay_texts: usize,
    pub top_hit: Option<String>,
    pub wake: WakeRequest,
    pub validation_error: Option<String>,
    pub idempotent: bool,
    pub main_warnings: Vec<AuditWarning>,
    pub overlay_warnings: Vec<AuditWarning>,
}

impl SurfaceFrameReport {
    /// Returns `true` when validation succeeded, `render()` was idempotent, and neither layer
    /// produced audit warnings.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.validation_error.is_none()
            && self.idempotent
            && self.main_warnings.is_empty()
            && self.overlay_warnings.is_empty()
    }
}

/// Double-click detection window (virtual ms) matching `glyph-app`.
const DOUBLE_CLICK_WINDOW_MS: u64 = 360;
/// Maximum pointer travel (logical px) between consecutive clicks to increment `click_count`.
const DOUBLE_CLICK_MAX_DIST_PX: f32 = 6.0;

struct CountingWakeSink(Arc<AtomicUsize>);
impl WakeSink for CountingWakeSink {
    fn wake(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// Deterministic headless Layer-1 test harness for any [`AppSurface`].
///
/// Replays serializable [`UiTape`] sequences (or direct [`SurfaceEvent`]s) with a virtual
/// monotonic millisecond clock, runs [`validate_surface_frame`] and [`audit_draw_list`] on both
/// `main` and `overlay` (with optional two-tier contrast auditing), checks `render()`
/// idempotence on every frame, and verifies strict 0 Hz idle behavior.
pub struct SurfaceTestHarness<S: AppSurface> {
    pub surface: S,
    pub env: SurfaceEnv,
    pub audit_config: AuditConfig,
    pub reports: Vec<SurfaceFrameReport>,
    pub last_frame: Option<SurfaceFrame>,
    pub last_actions: Vec<SurfaceAction>,
    pub all_actions: Vec<SurfaceAction>,
    pub pause_when_unfocused: Option<bool>,
    theme_state: ThemeState,
    wake_count: Arc<AtomicUsize>,
    pointer: (f32, f32),
    now_ms: u64,
    frame_seq: u32,
    configure_serial: u64,
    last_click: Option<(SurfaceButton, (f32, f32), u64, u8)>,
    last_wake: WakeRequest,
}

impl<S: AppSurface> SurfaceTestHarness<S> {
    /// Construct a deterministic headless harness for `surface` at logical `size`, booting from
    /// [`DesktopThemeBase::builtin_dark`] + `surface.describe().default_theme` (zero disk I/O)
    /// and [`AuditConfig::strict`].
    #[must_use]
    pub fn new(surface: S, size: (f32, f32)) -> Self {
        let desc = surface.describe();
        let theme_state =
            ThemeState::from_desktop_and_pref(DesktopThemeBase::builtin_dark(), desc.default_theme);
        let env = SurfaceEnv {
            metrics: SurfaceMetrics::new(size.0, size.1, 1.0),
            font: FontMetricsSnapshot::default(),
            caps: GrantedCapabilities::local_desktop(&desc.capabilities),
            theme: theme_state.resolved().clone(),
            desktop_theme_name: theme_state.desktop_theme_name().to_owned(),
            theme_pref: theme_state.preference().clone(),
            focused: true,
            visible: true,
        };
        Self::with_env_and_state(surface, env, theme_state, AuditConfig::strict())
    }

    /// Construct a harness with an explicit [`SurfaceEnv`] and [`AuditConfig`].
    #[must_use]
    pub fn with_env(surface: S, env: SurfaceEnv, audit_config: AuditConfig) -> Self {
        let base = DesktopThemeBase {
            preset_name: env.desktop_theme_name.clone(),
            tokens: env.theme.tokens.clone(),
            clear_color: env.theme.clear_color,
            font_family: None,
            font_weight: None,
        };
        let theme_state = ThemeState::from_desktop_and_pref(base, env.theme_pref.clone());
        Self::with_env_and_state(surface, env, theme_state, audit_config)
    }

    fn with_env_and_state(
        mut surface: S,
        env: SurfaceEnv,
        theme_state: ThemeState,
        audit_config: AuditConfig,
    ) -> Self {
        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake = WakeHandle::new(CountingWakeSink(Arc::clone(&wake_count)));
        let attach_step = surface.on_attach(&env, wake);
        let mut harness = Self {
            surface,
            env,
            audit_config,
            reports: Vec::new(),
            last_frame: None,
            last_actions: Vec::new(),
            all_actions: Vec::new(),
            pause_when_unfocused: None,
            theme_state,
            wake_count,
            pointer: (0.0, 0.0),
            now_ms: 0,
            frame_seq: 0,
            configure_serial: 0,
            last_click: None,
            last_wake: attach_step.wake,
        };
        harness.record_actions(attach_step.actions);
        let _ = harness.render_and_audit();
        harness
    }

    /// Enable the opt-in two-tier contrast audit (`4.5 / 2.8`) and re-audit the current frame.
    #[must_use]
    pub fn with_contrast_audit(mut self) -> Self {
        self.audit_config = self.audit_config.with_contrast_audit();
        self.reaudit_latest();
        self
    }

    /// Replace the [`AuditConfig`] and re-audit the current frame.
    #[must_use]
    pub fn with_audit_config(mut self, cfg: AuditConfig) -> Self {
        self.audit_config = cfg;
        self.reaudit_latest();
        self
    }

    /// Current virtual monotonic clock in milliseconds.
    #[must_use]
    pub const fn now_ms(&self) -> u64 {
        self.now_ms
    }

    /// Number of times a worker signaled the surface's [`WakeHandle`].
    #[must_use]
    pub fn wake_count(&self) -> usize {
        self.wake_count.load(Ordering::SeqCst)
    }

    /// Latest [`WakeRequest`] reported by the surface.
    #[must_use]
    pub const fn last_wake(&self) -> WakeRequest {
        self.last_wake
    }

    /// Deliver one [`SurfaceEvent`] directly to the surface, apply host-side theme actions, and
    /// render + audit when dirty (or keep the latest frame audited).
    pub fn deliver(&mut self, event: SurfaceEvent) -> &SurfaceFrameReport {
        match &event {
            SurfaceEvent::Focus { focused } => self.env.focused = *focused,
            SurfaceEvent::Visibility { visible } => self.env.visible = *visible,
            SurfaceEvent::PointerMove { x, y, .. }
            | SurfaceEvent::PointerButton { x, y, .. }
            | SurfaceEvent::Scroll { x, y, .. } => {
                self.pointer = (*x, *y);
            }
            _ => {}
        }
        let step = self.surface.on_event(event, &self.env);
        self.last_wake = step.wake;
        let actions = step.actions;
        self.record_actions(actions.clone());

        let mut theme_changed = false;
        for act in actions {
            match act {
                SurfaceAction::SetThemePreference { pref } => {
                    if self.theme_state.set_preference(pref) {
                        self.sync_env_theme();
                        theme_changed = true;
                    }
                }
                SurfaceAction::SetPauseWhenUnfocused { pause } => {
                    self.pause_when_unfocused = Some(pause);
                }
                _ => {}
            }
        }
        if theme_changed {
            let follow = self.surface.on_event(SurfaceEvent::ThemeChanged, &self.env);
            self.last_wake = follow.wake;
            self.record_actions(follow.actions);
            return self.render_and_audit();
        }
        if step.dirty || self.last_frame.is_none() {
            self.render_and_audit()
        } else {
            // Keep wake request updated on the latest report even when no redraw was needed.
            if let Some(last) = self.reports.last_mut() {
                last.wake = self.last_wake;
            }
            self.reports.last().expect("initial render exists")
        }
    }

    fn hit_id_at(&self, x: f32, y: f32) -> Option<String> {
        self.last_frame
            .as_ref()
            .and_then(|f| f.hit_test(x, y))
            .map(str::to_owned)
    }

    /// Translate and step a single [`UiEvent`] through the surface.
    pub fn step_ui_event(&mut self, event: &UiEvent) {
        match event {
            UiEvent::Resize { width, height } => {
                self.configure_serial = self.configure_serial.saturating_add(1);
                self.env.metrics =
                    SurfaceMetrics::new(*width, *height, self.env.metrics.scale_factor);
                let _ = self.deliver(SurfaceEvent::Configure {
                    serial: self.configure_serial,
                });
            }
            UiEvent::PointerMove { x, y } => {
                self.pointer = (*x, *y);
                let hit_id = self.hit_id_at(*x, *y);
                let _ = self.deliver(SurfaceEvent::PointerMove {
                    x: *x,
                    y: *y,
                    hit_id,
                    frame_seq: self.frame_seq,
                    mods: KeyMods::default(),
                });
            }
            UiEvent::PointerDown { x, y, button } => {
                self.pointer = (*x, *y);
                let btn = map_pointer_button(*button);
                let click_count = self.next_click_count(btn, (*x, *y));
                let hit_id = self.hit_id_at(*x, *y);
                let _ = self.deliver(SurfaceEvent::PointerButton {
                    button: btn,
                    pressed: true,
                    x: *x,
                    y: *y,
                    hit_id,
                    click_count,
                    frame_seq: self.frame_seq,
                    mods: KeyMods::default(),
                });
            }
            UiEvent::PointerUp { x, y, button } => {
                self.pointer = (*x, *y);
                let btn = map_pointer_button(*button);
                let hit_id = self.hit_id_at(*x, *y);
                let _ = self.deliver(SurfaceEvent::PointerButton {
                    button: btn,
                    pressed: false,
                    x: *x,
                    y: *y,
                    hit_id,
                    click_count: 0,
                    frame_seq: self.frame_seq,
                    mods: KeyMods::default(),
                });
            }
            UiEvent::Scroll { x, y, dx, dy } => {
                self.pointer = (*x, *y);
                let _ = self.deliver(SurfaceEvent::Scroll {
                    x: *x,
                    y: *y,
                    dx: *dx,
                    dy: *dy,
                    unit: SurfaceScrollUnit::Lines,
                    timestamp_ms: self.now_ms,
                    mods: KeyMods::default(),
                });
            }
            UiEvent::Text { text } => {
                let _ = self.deliver(SurfaceEvent::ImeCommit { text: text.clone() });
            }
            UiEvent::Key { key, mods } => {
                let key_mods = KeyMods::from_bits(*mods);
                let text = if !key_mods.primary()
                    && key.chars().count() == 1
                    && !key.chars().next().is_some_and(char::is_control)
                {
                    Some(key.clone())
                } else {
                    None
                };
                let _ = self.deliver(SurfaceEvent::Key {
                    key: key.clone(),
                    code: None,
                    text,
                    pressed: true,
                    repeat: false,
                    mods: key_mods,
                });
                let _ = self.deliver(SurfaceEvent::Key {
                    key: key.clone(),
                    code: None,
                    text: None,
                    pressed: false,
                    repeat: false,
                    mods: key_mods,
                });
            }
            UiEvent::Tick { dt_secs } => {
                if dt_secs.is_finite() && *dt_secs > 0.0 {
                    let advance_ms = (*dt_secs * 1000.0).round().max(1.0) as u64;
                    self.now_ms = self.now_ms.saturating_add(advance_ms);
                    let _ = self.deliver(SurfaceEvent::Tick { dt_secs: *dt_secs });
                }
            }
        }
    }

    /// Replay every [`UiEvent`] in `tape` in order.
    pub fn replay(&mut self, tape: &UiTape) {
        for ev in &tape.events {
            self.step_ui_event(ev);
        }
    }

    /// Deliver [`SurfaceEvent::Focus`] and update [`Self::env`].
    pub fn set_focused(&mut self, focused: bool) -> &SurfaceFrameReport {
        self.env.focused = focused;
        self.deliver(SurfaceEvent::Focus { focused })
    }

    /// Deliver [`SurfaceEvent::Visibility`] and update [`Self::env`].
    pub fn set_visible(&mut self, visible: bool) -> &SurfaceFrameReport {
        self.env.visible = visible;
        self.deliver(SurfaceEvent::Visibility { visible })
    }

    /// Update the active theme in [`Self::env`] (and synchronized internal [`ThemeState`]) and
    /// deliver [`SurfaceEvent::ThemeChanged`].
    pub fn set_theme(
        &mut self,
        theme: ResolvedTheme,
        desktop_theme_name: impl Into<String>,
        pref: ThemePreference,
    ) -> &SurfaceFrameReport {
        let desktop_name = desktop_theme_name.into();
        let base =
            DesktopThemeBase::from_preset_name(&desktop_name).unwrap_or_else(|| DesktopThemeBase {
                preset_name: desktop_name.clone(),
                tokens: theme.tokens.clone(),
                clear_color: theme.clear_color,
                font_family: None,
                font_weight: None,
            });
        let _ = self.theme_state.set_desktop_base(base);
        let _ = self.theme_state.set_preference(pref.clone());
        let _ = self
            .theme_state
            .set_char_aspect(self.env.font.mono_char_aspect);
        self.env.theme = theme;
        self.env.desktop_theme_name = desktop_name;
        self.env.theme_pref = pref;
        self.deliver(SurfaceEvent::ThemeChanged)
    }

    /// Deliver [`SurfaceEvent::Wake`] (simulating a worker calling [`WakeHandle::wake`]).
    pub fn pump_wake(&mut self) -> &SurfaceFrameReport {
        self.deliver(SurfaceEvent::Wake)
    }

    /// Pump [`SurfaceEvent::Tick`] at `dt_secs` while [`Self::last_wake`] is
    /// [`WakeRequest::NextFrame`], up to `max_ticks`, returning the final [`WakeRequest`].
    pub fn settle(&mut self, max_ticks: usize, dt_secs: f32) -> WakeRequest {
        let dt = if dt_secs.is_finite() && dt_secs > 0.0 {
            dt_secs
        } else {
            1.0 / 60.0
        };
        let advance_ms = (dt * 1000.0).round().max(1.0) as u64;
        for _ in 0..max_ticks {
            if self.last_wake != WakeRequest::NextFrame {
                break;
            }
            self.now_ms = self.now_ms.saturating_add(advance_ms);
            let _ = self.deliver(SurfaceEvent::Tick { dt_secs: dt });
        }
        self.last_wake
    }

    /// Render the surface twice (checking idempotence), validate the frame with
    /// [`validate_surface_frame`], audit both `main` and `overlay`, and push a
    /// [`SurfaceFrameReport`].
    pub fn render_and_audit(&mut self) -> &SurfaceFrameReport {
        let frame1 = self.surface.render(&self.env);
        let frame2 = self.surface.render(&self.env);
        let idempotent = frame1 == frame2;
        let validation_error = validate_surface_frame(&frame1).err();
        let (main_warnings, overlay_warnings) = self.audit_frame(&frame1);

        self.frame_seq = self.frame_seq.saturating_add(1);
        self.last_wake = frame1.wake;
        let top_hit = frame1
            .hit_test(self.pointer.0, self.pointer.1)
            .map(str::to_owned);
        let report = SurfaceFrameReport {
            step: self.reports.len(),
            frame_seq: self.frame_seq,
            size: frame1.main.size,
            main_rects: frame1.main.rects.len(),
            main_texts: frame1.main.texts.len(),
            overlay_rects: frame1.overlay.as_ref().map_or(0, |o| o.rects.len()),
            overlay_texts: frame1.overlay.as_ref().map_or(0, |o| o.texts.len()),
            top_hit,
            wake: frame1.wake,
            validation_error,
            idempotent,
            main_warnings,
            overlay_warnings,
        };
        self.last_frame = Some(frame1);
        self.reports.push(report);
        self.reports.last().expect("just pushed")
    }

    /// Detach the hosted surface cleanly (`AppSurface::on_detach`).
    pub fn detach(&mut self) {
        self.surface.on_detach();
    }

    /// Total number of audit warnings across both layers across all recorded frames.
    #[must_use]
    pub fn total_warnings(&self) -> usize {
        self.reports
            .iter()
            .map(|r| r.main_warnings.len() + r.overlay_warnings.len())
            .sum()
    }

    /// Assert that every recorded frame passed validation, was render-idempotent, and produced
    /// zero audit warnings on both `main` and `overlay`.
    pub fn assert_clean(&self) {
        for r in &self.reports {
            assert!(
                r.validation_error.is_none(),
                "step {} failed validate_surface_frame: {:?}",
                r.step,
                r.validation_error
            );
            assert!(
                r.idempotent,
                "step {} render() was not idempotent across back-to-back calls",
                r.step
            );
            assert!(
                r.main_warnings.is_empty(),
                "step {} main audit warnings: {:?}",
                r.step,
                r.main_warnings
            );
            assert!(
                r.overlay_warnings.is_empty(),
                "step {} overlay audit warnings: {:?}",
                r.step,
                r.overlay_warnings
            );
        }
    }

    /// Assert the surface currently demands strict 0 Hz idle ([`WakeRequest::Idle`]).
    pub fn assert_idle(&self) {
        assert_eq!(
            self.last_wake,
            WakeRequest::Idle,
            "expected strict 0 Hz idle (WakeRequest::Idle), got {:?}",
            self.last_wake
        );
    }

    /// Send `Focus { focused: false }` and assert the surface drops to strict 0 Hz idle.
    pub fn assert_zero_hz_on_unfocus(&mut self) {
        let _ = self.set_focused(false);
        self.assert_idle();
    }

    fn audit_frame(&self, frame: &SurfaceFrame) -> (Vec<AuditWarning>, Vec<AuditWarning>) {
        let effective_clear = frame.clear_color.unwrap_or(self.env.theme.clear_color);
        let cfg = self
            .audit_config
            .for_theme(&self.env.theme.tokens)
            .with_canvas_bg(effective_clear);
        let mut main_warnings = Vec::new();
        audit_draw_list(&frame.main, &cfg, &mut main_warnings);
        let mut overlay_warnings = Vec::new();
        if let Some(ov) = &frame.overlay {
            audit_draw_list(ov, &cfg, &mut overlay_warnings);
        }
        (main_warnings, overlay_warnings)
    }

    fn reaudit_latest(&mut self) {
        if let Some(frame) = self.last_frame.as_ref() {
            let (main_warnings, overlay_warnings) = self.audit_frame(frame);
            if let Some(report) = self.reports.last_mut() {
                report.main_warnings = main_warnings;
                report.overlay_warnings = overlay_warnings;
            }
        }
    }

    fn sync_env_theme(&mut self) {
        self.env.theme = self.theme_state.resolved().clone();
        self.env.desktop_theme_name = self.theme_state.desktop_theme_name().to_owned();
        self.env.theme_pref = self.theme_state.preference().clone();
    }

    fn record_actions(&mut self, actions: Vec<SurfaceAction>) {
        self.all_actions.extend(actions.iter().cloned());
        self.last_actions = actions;
    }

    fn next_click_count(&mut self, button: SurfaceButton, pos: (f32, f32)) -> u8 {
        let count = match self.last_click {
            Some((prev_btn, (px, py), prev_ms, prev_count))
                if prev_btn == button
                    && self.now_ms >= prev_ms
                    && self.now_ms - prev_ms <= DOUBLE_CLICK_WINDOW_MS
                    && (pos.0 - px).hypot(pos.1 - py) <= DOUBLE_CLICK_MAX_DIST_PX =>
            {
                prev_count.saturating_add(1).min(3)
            }
            _ => 1,
        };
        self.last_click = Some((button, pos, self.now_ms, count));
        count
    }
}

const fn map_pointer_button(button: PointerButton) -> SurfaceButton {
    match button {
        PointerButton::Left => SurfaceButton::Left,
        PointerButton::Right => SurfaceButton::Right,
        PointerButton::Middle => SurfaceButton::Middle,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::palette::{build_palette, PaletteEntry, PaletteModel};
    use crate::scroll::ScrollState;
    use crate::text_input::TextInputState;
    use crate::theme::ThemeTokens;

    #[test]
    fn tape_replays_palette_interaction_deterministically_with_zero_warnings() {
        // Place click directly inside the first visible palette item row (top-anchored card at
        // ~14.5% of 800 = 116 px, header ~48 px -> first item row around y = 180..205 px).
        let mut tape = UiTape::new();
        tape.resize(1280.0, 800.0)
            .type_text("term")
            .scroll(640.0, 220.0, 0.0, 2.0)
            .tick(1.0 / 60.0)
            .tick(1.0 / 60.0)
            .click(640.0, 185.0);

        // Tape round-trips cleanly through JSON for reproducible failure artifacts.
        let json = serde_json::to_string(&tape).expect("serialize tape");
        let parsed: UiTape = serde_json::from_str(&json).expect("deserialize tape");
        assert_eq!(parsed, tape);

        #[derive(Default)]
        struct PaletteState {
            vp: (f32, f32),
            input: TextInputState,
            scroll: ScrollState,
            clicks: usize,
        }

        let run_once = || {
            let mut h = UiHarness::new(PaletteState::default(), AuditConfig::default());
            let theme = ThemeTokens::dark();
            h.replay(&parsed, |st, ev, prev_dl| {
                match ev {
                    UiEvent::Resize { width, height } => st.vp = (*width, *height),
                    UiEvent::Text { text } => {
                        let _ = st.input.insert_str(text);
                    }
                    UiEvent::Scroll { dy, .. } => {
                        st.scroll.on_pixel_delta(*dy * 24.0);
                    }
                    UiEvent::Tick { dt_secs } => {
                        st.scroll.step(*dt_secs);
                    }
                    UiEvent::PointerDown { x, y, .. }
                        if prev_dl.and_then(|d| d.hit_test(*x, *y)).is_some() =>
                    {
                        st.clicks += 1;
                    }
                    _ => {}
                }
                let entries: Vec<PaletteEntry> = (0..12)
                    .map(|i| PaletteEntry::Item {
                        index: i,
                        label: format!("Terminal command {i}"),
                        shortcut: "Mod+T".to_owned(),
                        category: "Terminals".to_owned(),
                        glyph: String::new(),
                    })
                    .collect();
                st.scroll.set_bounds(12.0 * 32.0, 200.0);
                let model = PaletteModel {
                    query: st.input.as_str().to_owned(),
                    query_cursor: Some(st.input.cursor_chars()),
                    entries,
                    selected: 0,
                    scroll_px: st.scroll.offset_px(),
                    ..PaletteModel::default()
                };
                build_palette(&model, st.vp, &theme)
            });
            (h.reports, h.state.clicks, h.state.input.as_str().to_owned())
        };

        let (r1, c1, q1) = run_once();
        let (r2, c2, q2) = run_once();
        assert_eq!(r1, r2, "replay must be bit-for-bit deterministic");
        assert!(
            c1 >= 1,
            "expected click to hit a live palette row; clicks={c1}"
        );
        assert_eq!(c1, c2);
        assert_eq!(q1, "term");
        assert_eq!(q1, q2);
        assert!(
            r1.iter().all(|r| r.warnings.is_empty()),
            "expected zero audit warnings across palette replay: {r1:?}"
        );
    }

    #[test]
    fn surface_test_harness_replays_tape_audits_both_layers_and_enforces_invariants() {
        use crate::audit::AuditKind;
        use crate::draw::{UiHitBox, UiRect, UiText};
        use crate::surface::{CapabilityRequest, SurfaceDescriptor};

        #[derive(Default)]
        struct DemoSurface {
            clicks: u32,
            double_clicks: u32,
            scroll_sum: f32,
            last_scroll_ms: u64,
            typed: String,
            keys_down: usize,
            modal_open: bool,
            anim_left: f32,
            woke: usize,
            detached: bool,
            wake_handle: Option<WakeHandle>,
            // Counterfactual defect toggles
            non_idempotent: bool,
            render_calls: usize,
            bad_overlay_contrast: bool,
            invalid_hit_id: bool,
        }

        impl AppSurface for DemoSurface {
            fn describe(&self) -> SurfaceDescriptor {
                SurfaceDescriptor {
                    app_id: "org.glyph.demo".into(),
                    title: "Demo".into(),
                    initial_size: (400, 300),
                    min_size: (200.0, 150.0),
                    takes_key_focus: true,
                    default_theme: ThemePreference::FollowDesktop,
                    capabilities: CapabilityRequest::default(),
                }
            }

            fn on_attach(&mut self, _env: &SurfaceEnv, wake: WakeHandle) -> crate::SurfaceStep {
                self.wake_handle = Some(wake);
                crate::SurfaceStep {
                    dirty: true,
                    wake: WakeRequest::Idle,
                    actions: Vec::new(),
                }
            }

            fn on_event(&mut self, event: SurfaceEvent, _env: &SurfaceEnv) -> crate::SurfaceStep {
                match event {
                    SurfaceEvent::Configure { .. } | SurfaceEvent::ThemeChanged => {
                        crate::SurfaceStep {
                            dirty: true,
                            wake: WakeRequest::Idle,
                            actions: Vec::new(),
                        }
                    }
                    SurfaceEvent::Focus { focused: false } => {
                        self.anim_left = 0.0;
                        crate::SurfaceStep {
                            dirty: true,
                            wake: WakeRequest::Idle,
                            actions: Vec::new(),
                        }
                    }
                    SurfaceEvent::PointerButton {
                        pressed: true,
                        hit_id,
                        click_count,
                        ..
                    } => {
                        if hit_id.as_deref() == Some("btn:go") {
                            self.clicks += 1;
                            if click_count >= 2 {
                                self.double_clicks += 1;
                            }
                            self.anim_left = 0.05;
                            return crate::SurfaceStep {
                                dirty: true,
                                wake: WakeRequest::NextFrame,
                                actions: vec![SurfaceAction::SetThemePreference {
                                    pref: ThemePreference::Preset {
                                        name: "tokyo_night".into(),
                                        patch: None,
                                    },
                                }],
                            };
                        }
                        if hit_id.as_deref() == Some("modal:close") {
                            self.modal_open = false;
                        }
                        crate::SurfaceStep {
                            dirty: true,
                            wake: WakeRequest::Idle,
                            actions: Vec::new(),
                        }
                    }
                    SurfaceEvent::Scroll {
                        dy, timestamp_ms, ..
                    } => {
                        self.scroll_sum += dy;
                        self.last_scroll_ms = timestamp_ms;
                        crate::SurfaceStep {
                            dirty: true,
                            wake: WakeRequest::Idle,
                            actions: Vec::new(),
                        }
                    }
                    SurfaceEvent::ImeCommit { text } => {
                        self.typed.push_str(&text);
                        crate::SurfaceStep {
                            dirty: true,
                            wake: WakeRequest::Idle,
                            actions: Vec::new(),
                        }
                    }
                    SurfaceEvent::Key {
                        key, pressed: true, ..
                    } => {
                        self.keys_down += 1;
                        if key == "m" {
                            self.modal_open = true;
                        }
                        crate::SurfaceStep {
                            dirty: true,
                            wake: WakeRequest::Idle,
                            actions: Vec::new(),
                        }
                    }
                    SurfaceEvent::Tick { dt_secs } => {
                        self.anim_left = (self.anim_left - dt_secs).max(0.0);
                        let wake = if self.anim_left > 0.0 {
                            WakeRequest::NextFrame
                        } else {
                            WakeRequest::Idle
                        };
                        crate::SurfaceStep {
                            dirty: true,
                            wake,
                            actions: Vec::new(),
                        }
                    }
                    SurfaceEvent::Wake => {
                        self.woke += 1;
                        crate::SurfaceStep {
                            dirty: true,
                            wake: WakeRequest::Idle,
                            actions: Vec::new(),
                        }
                    }
                    _ => crate::SurfaceStep::default(),
                }
            }

            fn render(&mut self, env: &SurfaceEnv) -> SurfaceFrame {
                self.render_calls += 1;
                let (w, h) = env.metrics.logical_size;
                let mut main = UiDrawList::new(w, h);
                let x_off = if self.non_idempotent {
                    self.render_calls as f32
                } else {
                    0.0
                };
                main.rects.push(UiRect {
                    rect: [10.0 + x_off, 10.0, 120.0, 32.0],
                    fill: env.theme.tokens.bg_panel.0,
                    border: env.theme.tokens.border_subtle.0,
                    border_width: 1.0,
                    radius: 4.0,
                    corners: 0,
                    z: 0.04,
                });
                main.texts.push(UiText::plain(
                    [18.0, 18.0],
                    "Go",
                    env.theme.tokens.text_primary.0,
                    13.0,
                    Some(100.0),
                    0.14,
                ));
                main.hit_boxes.push(UiHitBox {
                    id: if self.invalid_hit_id {
                        "bad\nid".into()
                    } else {
                        "btn:go".into()
                    },
                    rect: [10.0, 10.0, 120.0, 32.0],
                });

                let overlay = self.modal_open.then(|| {
                    let mut ov = UiDrawList::new(w, h);
                    ov.rects.push(UiRect {
                        rect: [40.0, 40.0, 200.0, 120.0],
                        fill: env.theme.tokens.bg_raised.0,
                        border: env.theme.tokens.border_focused.0,
                        border_width: 1.0,
                        radius: 6.0,
                        corners: 0,
                        z: 0.14,
                    });
                    ov.texts.push(UiText::plain(
                        [52.0, 56.0],
                        "Modal",
                        if self.bad_overlay_contrast {
                            env.theme.tokens.bg_raised.0
                        } else {
                            env.theme.tokens.text_primary.0
                        },
                        13.0,
                        Some(160.0),
                        0.20,
                    ));
                    ov.hit_boxes.push(UiHitBox {
                        id: "modal:close".into(),
                        rect: [40.0, 40.0, 200.0, 120.0],
                    });
                    ov
                });

                let wake = if self.anim_left > 0.0 {
                    WakeRequest::NextFrame
                } else {
                    WakeRequest::Idle
                };
                SurfaceFrame {
                    main,
                    overlay,
                    clear_color: Some(env.theme.clear_color),
                    wake,
                }
            }

            fn on_detach(&mut self) {
                self.detached = true;
            }
        }

        // Happy path: replay tape, double-click, settle animation, open/close modal, wake, unfocus.
        let mut h =
            SurfaceTestHarness::new(DemoSurface::default(), (400.0, 300.0)).with_contrast_audit();
        let mut tape = UiTape::new();
        tape.resize(480.0, 320.0)
            .click(40.0, 20.0)
            .tick(0.1) // 100ms -> within 360ms double-click window
            .click(42.0, 20.0)
            .scroll(100.0, 100.0, 0.0, 3.0)
            .type_text("hi")
            .key("m", 0);
        h.replay(&tape);

        assert_eq!(h.surface.clicks, 2);
        assert_eq!(h.surface.double_clicks, 1);
        assert_eq!(h.env.theme.preset_name, "tokyo_night");
        assert_eq!(h.surface.scroll_sum, 3.0);
        assert_eq!(h.surface.last_scroll_ms, 100);
        assert_eq!(h.surface.typed, "hi");
        assert_eq!(h.surface.keys_down, 1);
        assert!(h.surface.modal_open);
        assert_eq!(h.settle(20, 1.0 / 60.0), WakeRequest::Idle);
        h.assert_idle();

        // Worker wake signal + pump.
        h.surface.wake_handle.as_ref().unwrap().wake();
        assert_eq!(h.wake_count(), 1);
        let _ = h.pump_wake();
        assert_eq!(h.surface.woke, 1);

        h.assert_clean();
        h.assert_zero_hz_on_unfocus();
        h.detach();
        assert!(h.surface.detached);

        // Counterfactual 1: non-idempotent render() is caught.
        let mut h_non_idem = SurfaceTestHarness::new(
            DemoSurface {
                non_idempotent: true,
                ..DemoSurface::default()
            },
            (400.0, 300.0),
        );
        assert!(!h_non_idem.reports[0].idempotent);
        h_non_idem.detach();

        // Counterfactual 2: invalid overlay contrast is caught when contrast audit is enabled.
        let mut h_contrast = SurfaceTestHarness::new(
            DemoSurface {
                modal_open: true,
                bad_overlay_contrast: true,
                ..DemoSurface::default()
            },
            (400.0, 300.0),
        )
        .with_contrast_audit();
        assert!(h_contrast.reports[0]
            .overlay_warnings
            .iter()
            .any(|w| w.kind == AuditKind::LowContrast));
        h_contrast.detach();

        // Counterfactual 3: invalid hit_id triggers validate_surface_frame error.
        let h_bad_wire = SurfaceTestHarness::new(
            DemoSurface {
                invalid_hit_id: true,
                ..DemoSurface::default()
            },
            (400.0, 300.0),
        );
        assert!(h_bad_wire.reports[0].validation_error.is_some());
    }
}
