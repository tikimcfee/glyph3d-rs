//! Layer-3 ergonomic application trait (`GlyphApp`), host control handle (`HostCtx`), worker
//! channel (`EventSink`), poller interface (`PollerControl`), pointer drag events (`DragEvent`),
//! and Layer-1 adapter (`KitSurface<A: GlyphApp>` implementing [`AppSurface`]).

use std::fmt;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, Weak};

use crate::draw::UiHitBox;
use crate::kit::focus::{KeyInput, KeyOutcome};
use crate::kit::frame::{BuiltFrame, FrameCtx};
use crate::kit::scroll_box::ScrollInput;
use crate::kit::settings_modal::SettingsAction;
use crate::scroll::DEFAULT_LINE_HEIGHT_PX;
use crate::surface::{
    AppSurface, CapabilityRequest, KeyMods, SurfaceAction, SurfaceButton, SurfaceDescriptor,
    SurfaceEnv, SurfaceEvent, SurfaceFrame, SurfaceScrollUnit, SurfaceStep, WakeHandle,
    WakeRequest,
};
use crate::theme::{DesktopThemeBase, ThemePreference, ThemeState};

/// Minimum pointer travel in logical pixels from press origin before a press promotes to a drag.
pub const DRAG_THRESHOLD_PX: f32 = 2.0;

/// Pure control interface for host-managed background pollers (`glyph-app`'s `FocusPoller`
/// implements this trait so `HostCtx` manages unfocused pause with zero dependency inversion).
pub trait PollerControl: Send + Sync {
    fn set_paused(&self, paused: bool);
    fn nudge(&self);
}

/// Lifecycle phase of a pointer-captured [`DragEvent`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragPhase {
    Start,
    Move,
    End,
}

/// Pointer-captured drag event delivered to [`GlyphApp::on_drag`].
///
/// Once started (`travel >= 2.0 px` on a single-click press), `Move` events continue delivering
/// even after the pointer leaves the original hit box until release or `Focus(false)` emits `End`.
#[derive(Clone, Debug, PartialEq)]
pub struct DragEvent {
    pub hit_id: String,
    pub phase: DragPhase,
    pub origin: (f32, f32),
    pub pos: (f32, f32),
    pub delta: (f32, f32),
    pub total_delta: (f32, f32),
    pub mods: KeyMods,
}

/// Thread-safe event sink allowing background workers to send typed `E` events into the UI loop
/// and wake the host immediately.
pub struct EventSink<E>(Arc<dyn Fn(E) -> bool + Send + Sync>);

impl<E> Clone for EventSink<E> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<E> fmt::Debug for EventSink<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EventSink(..)")
    }
}

impl<E: Send + 'static> EventSink<E> {
    /// Construct an [`EventSink`] from a thread-safe delivery closure.
    #[must_use]
    pub fn new(f: impl Fn(E) -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    /// Construct a disconnected no-op [`EventSink`] that always returns `false`.
    #[must_use]
    pub fn noop() -> Self {
        Self::new(|_| false)
    }

    /// Deliver `event` into the UI thread queue and signal the host to wake.
    pub fn send(&self, event: E) -> bool {
        (self.0)(event)
    }
}

/// Mutable host control handle passed into [`GlyphApp`] event callbacks (zero `winit`/`wgpu`).
pub struct HostCtx<E> {
    sink: EventSink<E>,
    theme_state: ThemeState,
    pause_when_unfocused: bool,
    focused: bool,
    fixture: bool,
    pollers: Vec<Weak<dyn PollerControl>>,
    pending_actions: Vec<SurfaceAction>,
    requested_wake: WakeRequest,
}

impl<E: Send + 'static> HostCtx<E> {
    /// Construct a [`HostCtx`] with initial theme state, pause setting, and fixture flag.
    #[must_use]
    pub fn new(
        sink: EventSink<E>,
        theme_state: ThemeState,
        pause_when_unfocused: bool,
        fixture: bool,
    ) -> Self {
        Self {
            sink,
            theme_state,
            pause_when_unfocused,
            focused: true,
            fixture,
            pollers: Vec::new(),
            pending_actions: Vec::new(),
            requested_wake: WakeRequest::Idle,
        }
    }

    /// Clone the thread-safe worker [`EventSink`].
    #[must_use]
    pub fn sink(&self) -> EventSink<E> {
        self.sink.clone()
    }

    /// Whether the app is running in deterministic `--fixture` / headless test mode.
    #[inline]
    #[must_use]
    pub const fn is_fixture(&self) -> bool {
        self.fixture
    }

    /// Whether the surface currently has host focus.
    #[inline]
    #[must_use]
    pub const fn is_focused(&self) -> bool {
        self.focused
    }

    /// Whether background pollers pause automatically when unfocused.
    #[inline]
    #[must_use]
    pub const fn pause_when_unfocused(&self) -> bool {
        self.pause_when_unfocused
    }

    /// Effective pause state applied to registered pollers (`pause_when_unfocused && !focused`).
    #[inline]
    #[must_use]
    pub const fn effective_paused(&self) -> bool {
        self.pause_when_unfocused && !self.focused
    }

    /// Current cached host [`ThemeState`].
    #[inline]
    #[must_use]
    pub const fn theme_state(&self) -> &ThemeState {
        &self.theme_state
    }

    /// Register a background poller so focus transitions and Settings pause toggles control it
    /// automatically.
    pub fn register_poller(&mut self, poller: Weak<dyn PollerControl>) {
        self.pollers.retain(|w| w.strong_count() > 0);
        if let Some(live) = poller.upgrade() {
            live.set_paused(self.effective_paused());
            self.pollers.push(poller);
        }
    }

    /// Propagate [`Self::effective_paused`] to every live registered poller.
    pub fn sync_pollers(&mut self) {
        let paused = self.effective_paused();
        self.pollers.retain(|w| {
            if let Some(live) = w.upgrade() {
                live.set_paused(paused);
                true
            } else {
                false
            }
        });
    }

    /// Immediately wake every live registered poller for an out-of-band refresh.
    pub fn nudge_pollers(&mut self) {
        self.pollers.retain(|w| {
            if let Some(live) = w.upgrade() {
                live.nudge();
                true
            } else {
                false
            }
        });
    }

    /// Request a host timer or next-frame wakeup (e.g. `WakeRequest::AfterMs { ms: 100 }` for
    /// ~10 Hz metering). Merges with any existing request using highest urgency.
    pub fn request_wake(&mut self, wake: WakeRequest) {
        self.requested_wake = merge_wake(self.requested_wake, wake);
    }

    /// Queue a Layer-1 [`SurfaceAction`] to be returned in [`SurfaceStep::actions`].
    pub fn push_action(&mut self, action: SurfaceAction) {
        self.pending_actions.push(action);
    }

    /// Update per-app [`ThemePreference`] and emit [`SurfaceAction::SetThemePreference`] to the
    /// host for persistence and authoritative `ThemeUpdate`.
    pub fn set_theme_preference(&mut self, pref: ThemePreference) -> bool {
        let changed = self.theme_state.set_preference(pref.clone());
        self.pending_actions
            .push(SurfaceAction::SetThemePreference { pref });
        changed
    }

    /// Cycle to the next built-in preset and emit [`SurfaceAction::SetThemePreference`].
    pub fn cycle_theme(&mut self) -> &str {
        self.theme_state.cycle_preset();
        let pref = self.theme_state.preference().clone();
        self.pending_actions
            .push(SurfaceAction::SetThemePreference { pref });
        self.theme_state.active_theme_name()
    }

    /// Apply a parsed [`SettingsAction`]: closes settings, updates theme preference, toggles
    /// `pause_when_unfocused` (syncing registered pollers immediately), and returns
    /// `Some(extra_id)` for [`SettingsAction::ExtraHit`] so app-specific rows are never swallowed.
    pub fn handle_settings_action(
        &mut self,
        action: SettingsAction,
        settings_open: &mut bool,
    ) -> Option<String> {
        match action {
            SettingsAction::Close => {
                *settings_open = false;
                None
            }
            SettingsAction::FollowDesktop => {
                self.set_theme_preference(ThemePreference::FollowDesktop);
                None
            }
            SettingsAction::FollowDesktopWithAppStyle => {
                let patch = self
                    .theme_state
                    .app_default_preference()
                    .patch()
                    .cloned()
                    .or_else(|| self.theme_state.preference().patch().cloned())
                    .unwrap_or_default();
                self.set_theme_preference(ThemePreference::FollowWithPatch { patch });
                None
            }
            SettingsAction::SelectPreset(name) => {
                self.set_theme_preference(ThemePreference::Preset { name, patch: None });
                None
            }
            SettingsAction::TogglePauseUnfocused => {
                self.pause_when_unfocused = !self.pause_when_unfocused;
                self.sync_pollers();
                self.pending_actions
                    .push(SurfaceAction::SetPauseWhenUnfocused {
                        pause: self.pause_when_unfocused,
                    });
                None
            }
            SettingsAction::ExtraHit(extra_id) => Some(extra_id),
        }
    }

    fn take_actions(&mut self) -> Vec<SurfaceAction> {
        std::mem::take(&mut self.pending_actions)
    }

    fn sync_from_env(&mut self, env: &SurfaceEnv) {
        self.focused = env.focused;
        let base =
            DesktopThemeBase::from_preset_name(&env.desktop_theme_name).unwrap_or_else(|| {
                DesktopThemeBase {
                    preset_name: env.desktop_theme_name.clone(),
                    tokens: env.theme.tokens.clone(),
                    clear_color: env.theme.clear_color,
                    font_family: None,
                    font_weight: None,
                }
            });
        let _ = self.theme_state.set_desktop_base(base);
        let _ = self.theme_state.set_preference(env.theme_pref.clone());
        let _ = self.theme_state.set_char_aspect(env.font.mono_char_aspect);
    }
}

/// Ergonomic pure-Rust application trait hosted by [`KitSurface`] across standalone `glyph-app`,
/// embedded Stage panes, hot-reload `cdylib`, and remote `glyph.ui.surface/v1` streams.
pub trait GlyphApp: Send {
    type Event: fmt::Debug + Send + 'static;
    type Layout: Default + Send;

    fn title(&self) -> &str;
    /// Stable Wayland `app_id`, X11 `WM_CLASS`, per-app config stem, and remote surface ID.
    fn app_id(&self) -> &str;
    fn default_size(&self) -> (u32, u32) {
        (1160, 800)
    }
    fn min_size(&self) -> (f32, f32) {
        (720.0, 500.0)
    }
    fn takes_key_focus(&self) -> bool {
        true
    }
    /// Compiled-in default theme identity (resolved by host against desktop base truth).
    fn default_theme_preference(&self) -> ThemePreference {
        ThemePreference::FollowDesktop
    }
    /// Explicit opt-in Layer-1 capability requests.
    fn capabilities(&self) -> CapabilityRequest {
        CapabilityRequest::default()
    }
    /// Return `true` when the app registers background pollers and wants the pause toggle shown
    /// in [`crate::kit::SettingsModalView`].
    fn supports_unfocused_pause(&self) -> bool {
        false
    }

    fn is_text_input_focused(&self) -> bool {
        false
    }
    fn is_animating(&self) -> bool {
        false
    }
    fn step_animations(&mut self, _dt_secs: f32) -> bool {
        false
    }
    /// Snap any in-flight finite ease animations (such as smooth wheel scroll eases) immediately
    /// to their target when focus is lost so unfocused surfaces stay at strict 0 Hz idle without
    /// leaving a scroll halfway settled.
    fn snap_animations(&mut self) -> bool {
        if !self.is_animating() {
            return false;
        }
        let mut changed = false;
        for _ in 0..8 {
            if self.step_animations(0.1) {
                changed = true;
            }
            if !self.is_animating() {
                break;
            }
        }
        changed || !self.is_animating()
    }
    fn sync_layout(&mut self, _layout: &Self::Layout) {}
    fn build_frame(&self, ctx: &FrameCtx<'_>) -> BuiltFrame<Self::Layout>;

    fn on_start(&mut self, _host: &mut HostCtx<Self::Event>) {}
    fn on_worker_event(&mut self, _event: Self::Event, _host: &mut HostCtx<Self::Event>) -> bool {
        false
    }
    fn on_click(
        &mut self,
        hit_id: &str,
        multi_mod: bool,
        is_double: bool,
        host: &mut HostCtx<Self::Event>,
    ) -> bool;
    fn on_drag(&mut self, _drag: &DragEvent, _host: &mut HostCtx<Self::Event>) -> bool {
        false
    }
    fn on_background_click(&mut self, _host: &mut HostCtx<Self::Event>) -> bool {
        false
    }
    fn on_key(&mut self, key: &KeyInput, host: &mut HostCtx<Self::Event>) -> KeyOutcome;
    fn on_ime_commit(&mut self, _text: String, _host: &mut HostCtx<Self::Event>) -> bool {
        false
    }
    fn on_paste(&mut self, text: String, host: &mut HostCtx<Self::Event>) -> bool {
        if self.is_text_input_focused() {
            self.on_ime_commit(text, host)
        } else {
            false
        }
    }
    fn on_scroll(
        &mut self,
        _cursor: (f32, f32),
        _hit_id: Option<&str>,
        _mods: KeyMods,
        _layout: Option<&Self::Layout>,
        _delta: ScrollInput,
        _host: &mut HostCtx<Self::Event>,
    ) -> bool {
        false
    }
    fn on_focus(&mut self, _focused: bool, _host: &mut HostCtx<Self::Event>) -> bool {
        false
    }
    /// Timer tick callback for periodic metering (`WakeRequest::AfterMs`) or non-scroll updates.
    fn on_tick(&mut self, _dt_secs: f32, _host: &mut HostCtx<Self::Event>) -> bool {
        false
    }
    fn on_shutdown(&mut self) {}
}

#[derive(Clone, Debug)]
struct PointerCapture {
    hit_id: String,
    origin: (f32, f32),
    last_pos: (f32, f32),
    last_mods: KeyMods,
    dragging: bool,
}

/// Universal Layer-1 [`AppSurface`] adapter hosting any [`GlyphApp`].
///
/// Manages the worker event channel (`EventSink` -> `WakeHandle`), hover tracking, pointer-captured
/// press-drag-release state machine, `FrameCtx` assembly, layout sync, and strict 0 Hz idle +
/// render idempotence invariants.
pub struct KitSurface<A: GlyphApp> {
    app: A,
    host: HostCtx<A::Event>,
    worker_rx: Option<Receiver<A::Event>>,
    hovered: Option<String>,
    pointer_capture: Option<PointerCapture>,
    last_layout: Option<A::Layout>,
    last_hit_boxes: Vec<UiHitBox>,
    attached: bool,
}

impl<A: GlyphApp> KitSurface<A> {
    /// Wrap `app` in a [`KitSurface`] ready to hand to `glyph-app`, Stage, or [`crate::SurfaceTestHarness`].
    #[must_use]
    pub fn new(app: A) -> Self {
        Self::with_fixture(app, false)
    }

    /// Wrap `app` in a [`KitSurface`] with an explicit deterministic `fixture` flag.
    #[must_use]
    pub fn with_fixture(app: A, fixture: bool) -> Self {
        let default_pref = app.default_theme_preference();
        let pause_default = app.supports_unfocused_pause();
        let theme_state =
            ThemeState::from_desktop_and_pref(DesktopThemeBase::builtin_dark(), default_pref);
        Self {
            app,
            host: HostCtx::new(EventSink::noop(), theme_state, pause_default, fixture),
            worker_rx: None,
            hovered: None,
            pointer_capture: None,
            last_layout: None,
            last_hit_boxes: Vec::new(),
            attached: false,
        }
    }

    /// Shared reference to the hosted [`GlyphApp`].
    #[inline]
    #[must_use]
    pub const fn app(&self) -> &A {
        &self.app
    }

    /// Mutable reference to the hosted [`GlyphApp`].
    #[inline]
    pub fn app_mut(&mut self) -> &mut A {
        &mut self.app
    }

    /// Shared reference to the [`HostCtx`].
    #[inline]
    #[must_use]
    pub const fn host(&self) -> &HostCtx<A::Event> {
        &self.host
    }

    /// Mutable reference to the [`HostCtx`].
    #[inline]
    pub fn host_mut(&mut self) -> &mut HostCtx<A::Event> {
        &mut self.host
    }

    /// Most recently rendered [`GlyphApp::Layout`] snapshot, if any.
    #[inline]
    #[must_use]
    pub const fn last_layout(&self) -> Option<&A::Layout> {
        self.last_layout.as_ref()
    }

    /// Configure initial `pause_when_unfocused` (e.g. restored from per-app config before attach).
    pub fn set_pause_when_unfocused(&mut self, paused: bool) {
        self.host.pause_when_unfocused = paused;
        self.host.sync_pollers();
    }

    /// Builder variant of [`Self::set_pause_when_unfocused`].
    #[must_use]
    pub fn with_pause_when_unfocused(mut self, paused: bool) -> Self {
        self.set_pause_when_unfocused(paused);
        self
    }

    /// Enqueue a typed worker event directly through the surface's [`EventSink`] (useful in
    /// headless harnesses before pumping `SurfaceEvent::Wake`).
    pub fn inject_event(&self, event: A::Event) -> bool {
        self.host.sink.send(event)
    }

    fn compute_wake(&self, env: &SurfaceEnv) -> WakeRequest {
        if !env.visible || !env.focused {
            return WakeRequest::Idle;
        }
        let anim_wake = if self.app.is_animating() {
            WakeRequest::NextFrame
        } else {
            WakeRequest::Idle
        };
        merge_wake(anim_wake, self.host.requested_wake)
    }

    fn finish_active_drag(&mut self, pos: Option<(f32, f32)>, mods: Option<KeyMods>) -> bool {
        let Some(cap) = self.pointer_capture.take() else {
            return false;
        };
        if !cap.dragging {
            return false;
        }
        let end_pos = pos.unwrap_or(cap.last_pos);
        let drag = DragEvent {
            hit_id: cap.hit_id,
            phase: DragPhase::End,
            origin: cap.origin,
            pos: end_pos,
            delta: (end_pos.0 - cap.last_pos.0, end_pos.1 - cap.last_pos.1),
            total_delta: (end_pos.0 - cap.origin.0, end_pos.1 - cap.origin.1),
            mods: mods.unwrap_or(cap.last_mods),
        };
        self.app.on_drag(&drag, &mut self.host)
    }

    fn drain_worker_events(&mut self) -> bool {
        let mut dirty = false;
        let pending: Vec<A::Event> = if let Some(rx) = &self.worker_rx {
            let mut out = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                out.push(ev);
            }
            out
        } else {
            Vec::new()
        };
        for ev in pending {
            if self.app.on_worker_event(ev, &mut self.host) {
                dirty = true;
            }
        }
        dirty
    }
}

impl<A: GlyphApp> AppSurface for KitSurface<A> {
    fn describe(&self) -> SurfaceDescriptor {
        SurfaceDescriptor {
            app_id: self.app.app_id().to_owned(),
            title: self.app.title().to_owned(),
            initial_size: self.app.default_size(),
            min_size: self.app.min_size(),
            takes_key_focus: self.app.takes_key_focus(),
            default_theme: self.app.default_theme_preference(),
            capabilities: self.app.capabilities(),
        }
    }

    fn on_attach(&mut self, env: &SurfaceEnv, wake: WakeHandle) -> SurfaceStep {
        let (tx, rx) = mpsc::channel::<A::Event>();
        let tx = Mutex::new(tx);
        self.worker_rx = Some(rx);
        self.host.sink = EventSink::new(move |ev| {
            let sent = tx.lock().is_ok_and(|guard| guard.send(ev).is_ok());
            if sent {
                wake.wake();
            }
            sent
        });
        self.host.sync_from_env(env);
        self.attached = true;
        self.app.on_start(&mut self.host);
        let _ = self.drain_worker_events();
        SurfaceStep {
            dirty: true,
            wake: self.compute_wake(env),
            actions: self.host.take_actions(),
        }
    }

    fn on_event(&mut self, event: SurfaceEvent, env: &SurfaceEnv) -> SurfaceStep {
        let mut dirty = false;

        match event {
            SurfaceEvent::Configure { .. } | SurfaceEvent::FontMetricsChanged => {
                let _ = self
                    .host
                    .theme_state
                    .set_char_aspect(env.font.mono_char_aspect);
                dirty = true;
            }
            SurfaceEvent::ThemeChanged => {
                self.host.sync_from_env(env);
                dirty = true;
            }
            SurfaceEvent::Focus { focused } => {
                self.host.focused = focused;
                self.host.sync_pollers();
                if !focused {
                    if self.finish_active_drag(None, None) {
                        dirty = true;
                    }
                    if self.app.snap_animations() {
                        dirty = true;
                    }
                }
                if self.app.on_focus(focused, &mut self.host) {
                    dirty = true;
                }
            }
            SurfaceEvent::Visibility { visible } => {
                if !visible {
                    if self.finish_active_drag(None, None) {
                        dirty = true;
                    }
                } else {
                    dirty = true;
                }
            }
            SurfaceEvent::PointerMove {
                x, y, hit_id, mods, ..
            } => {
                if self.hovered != hit_id {
                    self.hovered = hit_id;
                    dirty = true;
                }
                if let Some(cap) = self.pointer_capture.as_mut() {
                    cap.last_mods = mods;
                    if !cap.dragging {
                        let dist = (x - cap.origin.0).hypot(y - cap.origin.1);
                        if dist >= DRAG_THRESHOLD_PX {
                            cap.dragging = true;
                            let drag = DragEvent {
                                hit_id: cap.hit_id.clone(),
                                phase: DragPhase::Start,
                                origin: cap.origin,
                                pos: (x, y),
                                delta: (x - cap.origin.0, y - cap.origin.1),
                                total_delta: (x - cap.origin.0, y - cap.origin.1),
                                mods,
                            };
                            cap.last_pos = (x, y);
                            if self.app.on_drag(&drag, &mut self.host) {
                                dirty = true;
                            }
                        }
                    } else {
                        let drag = DragEvent {
                            hit_id: cap.hit_id.clone(),
                            phase: DragPhase::Move,
                            origin: cap.origin,
                            pos: (x, y),
                            delta: (x - cap.last_pos.0, y - cap.last_pos.1),
                            total_delta: (x - cap.origin.0, y - cap.origin.1),
                            mods,
                        };
                        cap.last_pos = (x, y);
                        if self.app.on_drag(&drag, &mut self.host) {
                            dirty = true;
                        }
                    }
                }
            }
            SurfaceEvent::PointerLeave => {
                if self.hovered.take().is_some() {
                    dirty = true;
                }
            }
            SurfaceEvent::PointerButton {
                button: SurfaceButton::Left,
                pressed: true,
                x,
                y,
                hit_id,
                click_count,
                mods,
                ..
            } => {
                if self.finish_active_drag(Some((x, y)), Some(mods)) {
                    dirty = true;
                }
                if let Some(id) = hit_id {
                    let is_double = click_count >= 2;
                    if !is_double {
                        self.pointer_capture = Some(PointerCapture {
                            hit_id: id.clone(),
                            origin: (x, y),
                            last_pos: (x, y),
                            last_mods: mods,
                            dragging: false,
                        });
                    }
                    if self
                        .app
                        .on_click(&id, mods.primary(), is_double, &mut self.host)
                    {
                        dirty = true;
                    }
                } else if self.app.on_background_click(&mut self.host) {
                    dirty = true;
                }
            }
            SurfaceEvent::PointerButton {
                button: SurfaceButton::Left,
                pressed: false,
                x,
                y,
                mods,
                ..
            } => {
                if self.finish_active_drag(Some((x, y)), Some(mods)) {
                    dirty = true;
                }
            }
            SurfaceEvent::PointerButton { .. } => {}
            SurfaceEvent::Scroll {
                x,
                y,
                dx,
                dy,
                unit,
                timestamp_ms,
                mods,
                ..
            } => {
                let hit_id = hit_test_boxes(&self.last_hit_boxes, x, y);
                // On macOS, Shift+wheel arrives on the horizontal axis (`dx`).
                let effective_dy =
                    if mods.shift && dy.abs() < f32::EPSILON && dx.abs() > f32::EPSILON {
                        dx
                    } else {
                        dy
                    };
                // While unfocused, snap discrete wheel ticks directly to pixels so unfocused
                // scrolling completes in one frame while honoring strict 0 Hz idle.
                let delta = match unit {
                    SurfaceScrollUnit::Pixels => ScrollInput::Pixel(effective_dy),
                    SurfaceScrollUnit::Lines if !env.focused => {
                        ScrollInput::Pixel(effective_dy * DEFAULT_LINE_HEIGHT_PX)
                    }
                    SurfaceScrollUnit::Lines => ScrollInput::Line {
                        lines: effective_dy,
                        now_ms: timestamp_ms,
                    },
                };
                if self.app.on_scroll(
                    (x, y),
                    hit_id,
                    mods,
                    self.last_layout.as_ref(),
                    delta,
                    &mut self.host,
                ) {
                    dirty = true;
                }
            }
            SurfaceEvent::ScrollSync { .. } => {}
            SurfaceEvent::Key {
                key,
                text,
                pressed: true,
                mods,
                ..
            } => {
                let input = KeyInput::from_surface_key(&key, text, mods);
                match self.app.on_key(&input, &mut self.host) {
                    KeyOutcome::Ignored => {}
                    KeyOutcome::Handled => dirty = true,
                    KeyOutcome::Quit => {
                        self.host.push_action(SurfaceAction::RequestClose);
                    }
                }
            }
            SurfaceEvent::Key { pressed: false, .. } => {}
            SurfaceEvent::ImeCommit { text } => {
                if self.app.is_text_input_focused()
                    && !text.is_empty()
                    && text.chars().any(|c| !c.is_control())
                    && self.app.on_ime_commit(text, &mut self.host)
                {
                    dirty = true;
                }
            }
            SurfaceEvent::Paste { text } => {
                if !text.is_empty() && self.app.on_paste(text, &mut self.host) {
                    dirty = true;
                }
            }
            SurfaceEvent::Tick { dt_secs } => {
                // One-shot `AfterMs` timer has now fired; clear before invoking callbacks so
                // `on_tick` re-arms only if periodic updates should continue.
                self.host.requested_wake = WakeRequest::Idle;
                if dt_secs.is_finite() && dt_secs > 0.0 {
                    if self.app.step_animations(dt_secs) {
                        dirty = true;
                    }
                    if self.app.on_tick(dt_secs, &mut self.host) {
                        dirty = true;
                    }
                }
            }
            SurfaceEvent::Wake => {
                if self.drain_worker_events() {
                    dirty = true;
                }
            }
            SurfaceEvent::ShaderStatus { .. } => {}
            SurfaceEvent::CloseRequested => {
                self.host.push_action(SurfaceAction::RequestClose);
            }
        }

        SurfaceStep {
            dirty,
            wake: self.compute_wake(env),
            actions: self.host.take_actions(),
        }
    }

    fn render(&mut self, env: &SurfaceEnv) -> SurfaceFrame {
        let has_app_patch = self.host.theme_state.has_app_patch() || env.theme_pref.has_patch();
        let pause_when_unfocused = self
            .app
            .supports_unfocused_pause()
            .then_some(self.host.pause_when_unfocused);
        let ctx = FrameCtx::from_surface_env(
            env,
            self.hovered.as_deref(),
            has_app_patch,
            pause_when_unfocused,
        );
        let built = self.app.build_frame(&ctx);
        self.app.sync_layout(&built.layout);
        self.last_hit_boxes = built
            .modal
            .as_ref()
            .map_or_else(|| built.main.hit_boxes.clone(), |m| m.hit_boxes.clone());
        self.last_layout = Some(built.layout);

        SurfaceFrame {
            main: built.main,
            overlay: built.modal,
            clear_color: Some(env.theme.clear_color),
            wake: self.compute_wake(env),
        }
    }

    fn on_detach(&mut self) {
        self.pointer_capture = None;
        self.app.on_shutdown();
        self.worker_rx = None;
        self.host.sink = EventSink::noop();
        self.attached = false;
    }
}

fn hit_test_boxes(boxes: &[UiHitBox], x: f32, y: f32) -> Option<&str> {
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    boxes.iter().rev().find_map(|hb| {
        let [rx, ry, rw, rh] = hb.rect;
        (x >= rx && x <= rx + rw && y >= ry && y <= ry + rh).then_some(hb.id.as_str())
    })
}

fn merge_wake(a: WakeRequest, b: WakeRequest) -> WakeRequest {
    match (a, b) {
        (WakeRequest::NextFrame, _) | (_, WakeRequest::NextFrame) => WakeRequest::NextFrame,
        (WakeRequest::AfterMs { ms: ma }, WakeRequest::AfterMs { ms: mb }) => {
            WakeRequest::AfterMs { ms: ma.min(mb) }
        }
        (WakeRequest::AfterMs { ms }, WakeRequest::Idle)
        | (WakeRequest::Idle, WakeRequest::AfterMs { ms }) => WakeRequest::AfterMs { ms },
        (WakeRequest::Idle, WakeRequest::Idle) => WakeRequest::Idle,
    }
}
