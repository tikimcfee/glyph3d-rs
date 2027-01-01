//! Unified `winit 0.30` standalone host runner driving any [`AppSurface`] (and [`GlyphApp`] via
//! [`KitSurface`]) with strict 0 Hz idle, `WakeRequest` timer scheduling, full pointer/drag/key/IME
//! bridging, Wayland `app_id` / X11 `WM_CLASS`, desktop theme hot-reload, and single-pass headless
//! `--capture`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use glyph_ui::kit::{GlyphApp, KitSurface};
use glyph_ui::{
    service_flags, AppSurface, CursorIcon, DesktopThemeBase, FontMetricsSnapshot,
    GrantedCapabilities, KeyMods, SurfaceAction, SurfaceButton, SurfaceDescriptor, SurfaceEnv,
    SurfaceEvent, SurfaceFrame, SurfaceMetrics, SurfaceScrollUnit, SurfaceStep, ThemeState,
    WakeHandle, WakeRequest, WakeSink,
};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize};
use winit::event::{
    ElementState, Ime, Modifiers, MouseButton, MouseScrollDelta, StartCause, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, NamedKey, PhysicalKey};
use winit::window::{CursorIcon as WinitCursorIcon, UserAttentionType, Window, WindowId};

use crate::cli::HostCliArgs;
use crate::prefs::{desktop_stage_config_path, load_app_prefs, save_app_prefs, AppPrefs};
use crate::renderer::{
    render_capture_to_png, resolve_effective_font, RenderOutcome, WindowRenderer,
};
use crate::theme_watch::{load_desktop_theme_or_default, DesktopThemeWatcher};

/// Multi-click window (`360 ms`) matching [`glyph_ui::SurfaceTestHarness`].
const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(360);
/// Maximum pointer travel (`6.0` logical px) between consecutive clicks to increment `click_count`.
const DOUBLE_CLICK_MAX_DIST_PX: f32 = 6.0;
/// Maximum inline UTF-8 bytes forwarded for IME commits (`32 KiB` per PROTOCOL.md §4.3).
pub(crate) const MAX_INLINE_TEXT_BYTES: usize = 32 * 1024;
/// Minimum clamped `AfterMs` timer interval.
const MIN_AFTER_MS: u32 = 1;
/// Maximum clamped `AfterMs` timer interval (`60 s`).
const MAX_AFTER_MS: u32 = 60_000;
/// Bounded backoff after swapchain acquire returns `Skipped` (prevents 100% CPU busy loops while
/// allowing automatic recovery after VT switch / GPU reset without requiring a window resize).
const SWAPCHAIN_RETRY_BACKOFF: Duration = Duration::from_millis(100);
/// Maximum consecutive `RenderOutcome::Skipped` auto-retries before settling to `ControlFlow::Wait`
/// (0 Hz idle) until the next resize, visibility/focus transition, or user input event.
const MAX_SKIPPED_AUTO_RETRIES: u8 = 5;

#[derive(Debug)]
enum RunnerEvent {
    SurfaceWake,
    DesktopThemeUpdated(Box<DesktopThemeBase>),
}

struct ProxyWakeSink(EventLoopProxy<RunnerEvent>);

impl WakeSink for ProxyWakeSink {
    fn wake(&self) {
        let _ = self.0.send_event(RunnerEvent::SurfaceWake);
    }
}

/// Launch any [`GlyphApp`] standalone (or render `--capture <OUT.PNG>` headlessly) by wrapping it
/// in [`KitSurface`] and delegating directly to [`run_surface`] (zero duplicated host code).
///
/// # Errors
/// Returns an error if GPU/window initialization or headless capture fails.
pub fn run<A: GlyphApp + 'static>(app: A, cli: &HostCliArgs) -> Result<()> {
    let mut surface = KitSurface::with_fixture(app, cli.fixture);
    if !cli.fixture && surface.app().supports_unfocused_pause() {
        let desc = surface.describe();
        let prefs = load_app_prefs(&desc.app_id, desc.default_theme);
        surface.set_pause_when_unfocused(prefs.pause_when_unfocused);
    }
    run_surface(Box::new(surface), cli)
}

/// Launch any Layer-1 [`AppSurface`] embedded inside Glyph3D Stage via SurfacePort (when
/// `--embed`, `--surface-socket <PATH>`, or `GLYPH_STAGE_SURFACE_SOCKET` is active without
/// `--standalone`), standalone on `winit 0.30` + `wgpu 30`, or via the single-pass headless GPU
/// `--capture <OUT.PNG>` path without opening an OS window.
///
/// # Errors
/// Returns an error if GPU/window initialization, SurfacePort embedding, event loop execution, or
/// capture fails.
pub fn run_surface(mut surface: Box<dyn AppSurface>, cli: &HostCliArgs) -> Result<()> {
    let desc = surface.describe();

    if let Some(out_path) = cli.capture.as_deref() {
        let (prefs, _desktop_bytes, desktop_base) = load_initial_config(&desc, cli);
        let size = cli.size.unwrap_or(desc.initial_size);
        return render_capture_to_png(
            &mut *surface,
            &prefs,
            desktop_base,
            prefs.theme_pref.clone(),
            cli.theme.as_deref(),
            size,
            out_path,
        );
    }

    #[cfg(unix)]
    {
        let env_socket = std::env::var(crate::cli::STAGE_SURFACE_SOCKET_ENV).ok();
        let target = cli.resolve_embed_target(env_socket.as_deref(), || {
            crate::embed::default_stage_surface_socket()
        })?;
        match target {
            Some(crate::cli::EmbedTarget::Explicit(sock)) => {
                return crate::embed::run_embedded(surface, cli, &sock);
            }
            Some(crate::cli::EmbedTarget::Auto(sock)) => {
                match crate::embed::try_run_embedded(surface, cli, &sock)? {
                    crate::embed::AutoEmbedOutcome::Ran => return Ok(()),
                    crate::embed::AutoEmbedOutcome::FallbackStandalone {
                        surface: returned,
                        reason,
                    } => {
                        log::warn!(
                            "glyph-app: {} ({}) unreachable: {reason}; falling back to standalone window (pass --embed to require embedding)",
                            crate::cli::STAGE_SURFACE_SOCKET_ENV,
                            sock.display(),
                        );
                        surface = returned;
                    }
                }
            }
            None => {}
        }
    }

    let (prefs, desktop_bytes, desktop_base) = load_initial_config(&desc, cli);

    let event_loop = EventLoop::<RunnerEvent>::with_user_event().build()?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = event_loop.create_proxy();

    let mut theme_state = ThemeState::new(
        desktop_base,
        desc.default_theme.clone(),
        prefs.theme_pref.clone(),
        cli.theme.clone(),
    );
    let initial_size = cli.size.unwrap_or(desc.initial_size);
    let env = SurfaceEnv {
        metrics: SurfaceMetrics::new(initial_size.0 as f32, initial_size.1 as f32, 1.0),
        font: FontMetricsSnapshot {
            base_font_px: theme_state.tokens().font_px,
            ..FontMetricsSnapshot::default()
        },
        caps: GrantedCapabilities::local_desktop(&desc.capabilities),
        theme: theme_state.resolved().clone(),
        desktop_theme_name: theme_state.desktop_theme_name().to_owned(),
        theme_pref: theme_state.preference().clone(),
        focused: true,
        visible: true,
    };
    let _ = theme_state.set_char_aspect(env.font.mono_char_aspect);

    // Desktop theme watcher is strictly disabled in `--fixture` mode or when CLI `--theme` pins
    // an ephemeral override.
    let theme_watcher = if !cli.fixture && cli.theme.is_none() {
        desktop_stage_config_path().map(|stage_path| {
            let watch_proxy = proxy.clone();
            DesktopThemeWatcher::start(stage_path, desktop_bytes, move |updated| {
                let _ = watch_proxy.send_event(RunnerEvent::DesktopThemeUpdated(Box::new(updated)));
            })
        })
    } else {
        None
    };

    let active_font = {
        let (dir, fam, wght) = resolve_effective_font(&prefs, theme_state.desktop_base());
        (dir, fam.map(str::to_owned), wght)
    };

    let mut runner = SurfaceRunner {
        surface,
        desc,
        prefs,
        fixture: cli.fixture,
        initial_size,
        theme_state,
        env,
        proxy,
        renderer: None,
        theme_watcher,
        active_font,
        last_frame: None,
        last_hovered_hit: None,
        cursor_pos: (0.0, 0.0),
        modifiers: Modifiers::default(),
        primary_button_held: false,
        last_click: None,
        boot_instant: Instant::now(),
        frame_seq: 0,
        configure_serial: 0,
        metrics_gen: 1,
        timer_deadline: None,
        swapchain_retry_at: None,
        skipped_auto_retries: 0,
        last_tick_at: None,
        last_anim_tick: None,
        current_cursor: CursorIcon::Default,
        attached: false,
        shutting_down: false,
        startup_error: None,
    };

    let run_res = event_loop.run_app(&mut runner);
    runner.ensure_detached();
    run_res?;
    if let Some(err) = runner.startup_error {
        return Err(err);
    }
    Ok(())
}

pub(crate) fn load_initial_config(
    desc: &SurfaceDescriptor,
    cli: &HostCliArgs,
) -> (AppPrefs, Option<Vec<u8>>, DesktopThemeBase) {
    if cli.fixture {
        // Strict fixture isolation: zero disk reads of apps/<id>.toml or stage.json.
        return (
            AppPrefs::default_for(desc.default_theme.clone(), true),
            None,
            DesktopThemeBase::builtin_dark(),
        );
    }
    let prefs = load_app_prefs(&desc.app_id, desc.default_theme.clone());
    let stage_path = desktop_stage_config_path();
    let (bytes, base) = load_desktop_theme_or_default(stage_path.as_deref());
    (prefs, bytes, base)
}

pub(crate) type ActiveFontSpec = (Option<std::path::PathBuf>, Option<String>, Option<f32>);

struct SurfaceRunner {
    surface: Box<dyn AppSurface>,
    desc: SurfaceDescriptor,
    prefs: AppPrefs,
    fixture: bool,
    initial_size: (u32, u32),
    theme_state: ThemeState,
    env: SurfaceEnv,
    proxy: EventLoopProxy<RunnerEvent>,
    renderer: Option<WindowRenderer>,
    theme_watcher: Option<DesktopThemeWatcher>,
    active_font: ActiveFontSpec,
    last_frame: Option<SurfaceFrame>,
    last_hovered_hit: Option<String>,
    cursor_pos: (f32, f32),
    modifiers: Modifiers,
    primary_button_held: bool,
    last_click: Option<(SurfaceButton, (f32, f32), Instant, u8)>,
    boot_instant: Instant,
    frame_seq: u32,
    configure_serial: u64,
    metrics_gen: u32,
    timer_deadline: Option<Instant>,
    swapchain_retry_at: Option<Instant>,
    skipped_auto_retries: u8,
    last_tick_at: Option<Instant>,
    last_anim_tick: Option<Instant>,
    current_cursor: CursorIcon,
    attached: bool,
    shutting_down: bool,
    startup_error: Option<anyhow::Error>,
}

impl SurfaceRunner {
    fn key_mods(&self) -> KeyMods {
        let s = self.modifiers.state();
        KeyMods {
            shift: s.shift_key(),
            ctrl: s.control_key(),
            alt: s.alt_key(),
            super_key: s.super_key(),
        }
    }

    fn request_redraw(&self) {
        if !self.env.visible {
            return;
        }
        if let Some(r) = &self.renderer {
            r.window.request_redraw();
        }
    }

    fn sync_env_theme(&mut self) {
        self.env.theme = self.theme_state.resolved().clone();
        self.env.desktop_theme_name = self.theme_state.desktop_theme_name().to_owned();
        self.env.theme_pref = self.theme_state.preference().clone();
        self.env.font.base_font_px = self.env.theme.tokens.font_px;
    }

    fn sync_control_flow(&self, event_loop: &ActiveEventLoop) {
        if self.env.visible {
            if let Some(deadline) = earliest_deadline(self.timer_deadline, self.swapchain_retry_at)
            {
                event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
                return;
            }
        }
        event_loop.set_control_flow(ControlFlow::Wait);
    }

    fn apply_wake_request(&mut self, event_loop: &ActiveEventLoop, wake: WakeRequest) {
        if !self.env.visible {
            self.timer_deadline = None;
            self.swapchain_retry_at = None;
            self.last_anim_tick = None;
            self.last_tick_at = None;
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        }
        match wake {
            WakeRequest::Idle => {
                self.timer_deadline = None;
                self.last_anim_tick = None;
                self.last_tick_at = None;
                self.sync_control_flow(event_loop);
            }
            WakeRequest::AfterMs { ms } => {
                let now = Instant::now();
                let deadline = merge_timer_deadline(self.timer_deadline, now, ms);
                self.timer_deadline = Some(deadline);
                self.last_tick_at.get_or_insert(now);
                self.last_anim_tick = None;
                self.sync_control_flow(event_loop);
            }
            WakeRequest::NextFrame => {
                self.timer_deadline = None;
                self.sync_control_flow(event_loop);
                if self.swapchain_retry_at.is_none() {
                    self.request_redraw();
                }
            }
        }
    }

    fn handle_step(&mut self, event_loop: &ActiveEventLoop, step: SurfaceStep) {
        let mut need_redraw = step.dirty;
        let mut theme_changed = false;

        for action in step.actions {
            match action {
                SurfaceAction::SetTitle { title } => {
                    if let Some(r) = &self.renderer {
                        r.window.set_title(&title);
                    }
                }
                SurfaceAction::SetUrgent { urgent } => {
                    if let Some(r) = &self.renderer {
                        r.window.request_user_attention(
                            urgent.then_some(UserAttentionType::Informational),
                        );
                    }
                }
                SurfaceAction::SetCursor { icon } => {
                    if icon != self.current_cursor {
                        self.current_cursor = icon;
                        if let Some(r) = &self.renderer {
                            r.window.set_cursor(map_cursor_icon(icon));
                        }
                    }
                }
                SurfaceAction::SetImeCursorArea { rect } => {
                    if let Some(r) = &self.renderer {
                        let [x, y, w, h] = rect;
                        if x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite() {
                            r.window.set_ime_cursor_area(
                                LogicalPosition::new(f64::from(x), f64::from(y)),
                                LogicalSize::new(f64::from(w.max(1.0)), f64::from(h.max(1.0))),
                            );
                        }
                    }
                }
                SurfaceAction::SetThemePreference { pref } => {
                    self.prefs.theme_pref = pref.clone();
                    if !self.fixture {
                        if let Err(e) = save_app_prefs(&self.desc.app_id, &self.prefs) {
                            log::warn!(
                                "glyph-app: failed to persist per-app prefs for {}: {e}",
                                self.desc.app_id
                            );
                        }
                    }
                    if self.theme_state.set_preference(pref) {
                        self.sync_env_theme();
                        theme_changed = true;
                        need_redraw = true;
                    }
                }
                SurfaceAction::SetPauseWhenUnfocused { pause } => {
                    self.prefs.pause_when_unfocused = pause;
                    if !self.fixture {
                        if let Err(e) = save_app_prefs(&self.desc.app_id, &self.prefs) {
                            log::warn!(
                                "glyph-app: failed to persist per-app prefs for {}: {e}",
                                self.desc.app_id
                            );
                        }
                    }
                }
                SurfaceAction::RequestClose => {
                    self.shutdown(event_loop);
                    return;
                }
                SurfaceAction::CopyClipboard { .. }
                | SurfaceAction::OpenUri { .. }
                | SurfaceAction::RegisterShader(_)
                | SurfaceAction::UnregisterShader { .. } => {}
            }
        }

        if theme_changed {
            let follow = self.surface.on_event(SurfaceEvent::ThemeChanged, &self.env);
            self.handle_step(event_loop, follow);
            need_redraw = true;
        } else {
            self.apply_wake_request(event_loop, step.wake);
        }

        if need_redraw {
            self.request_redraw();
        }
    }

    fn deliver(&mut self, event_loop: &ActiveEventLoop, event: SurfaceEvent) {
        if self.shutting_down || !self.attached {
            return;
        }
        let step = self.surface.on_event(event, &self.env);
        self.handle_step(event_loop, step);
    }

    fn maybe_fire_timers(&mut self, event_loop: &ActiveEventLoop) {
        if !self.env.visible || self.shutting_down || !self.attached {
            self.timer_deadline = None;
            self.swapchain_retry_at = None;
            self.last_tick_at = None;
            return;
        }
        let now = Instant::now();
        if let Some(retry_at) = self.swapchain_retry_at {
            if now >= retry_at {
                self.swapchain_retry_at = None;
                self.request_redraw();
            }
        }
        if let Some(deadline) = self.timer_deadline {
            if now >= deadline {
                self.timer_deadline = None;
                let dt_secs = self
                    .last_tick_at
                    .map_or(0.016, |prev| {
                        now.saturating_duration_since(prev).as_secs_f32()
                    })
                    .clamp(1e-4, 60.0);
                self.last_tick_at = Some(now);
                self.deliver(event_loop, SurfaceEvent::Tick { dt_secs });
            }
        }
        self.sync_control_flow(event_loop);
    }

    fn handle_desktop_theme_update(
        &mut self,
        event_loop: &ActiveEventLoop,
        updated: DesktopThemeBase,
    ) {
        let next_font: ActiveFontSpec = {
            let (dir, fam, wght) = resolve_effective_font(&self.prefs, &updated);
            (dir, fam.map(str::to_owned), wght)
        };
        let font_changed = next_font != self.active_font;
        let mut reloaded_font = false;

        if font_changed {
            if let Some(renderer) = self.renderer.as_mut() {
                if let Some(new_aspect) = renderer.reload_font(
                    next_font.1.as_deref(),
                    next_font.2,
                    next_font.0.as_deref(),
                ) {
                    self.active_font = next_font;
                    self.metrics_gen = self.metrics_gen.saturating_add(1);
                    self.env.font =
                        renderer.font_metrics(self.metrics_gen, self.theme_state.tokens().font_px);
                    let _ = self.theme_state.set_char_aspect(new_aspect);
                    self.sync_env_theme();
                    reloaded_font = true;
                }
            }
        }

        let theme_changed = self.theme_state.set_desktop_base(updated);
        self.sync_env_theme();

        if reloaded_font {
            self.deliver(event_loop, SurfaceEvent::FontMetricsChanged);
            self.request_redraw();
        }
        if theme_changed {
            self.deliver(event_loop, SurfaceEvent::ThemeChanged);
            self.request_redraw();
        }
    }

    fn next_click_count(&mut self, button: SurfaceButton, pos: (f32, f32), now: Instant) -> u8 {
        let count = compute_click_count(self.last_click, button, pos, now);
        self.last_click = Some((button, pos, now, count));
        count
    }

    fn shutdown(&mut self, event_loop: &ActiveEventLoop) {
        if self.shutting_down {
            return;
        }
        self.shutting_down = true;
        self.timer_deadline = None;
        self.swapchain_retry_at = None;
        self.last_anim_tick = None;
        self.last_tick_at = None;
        self.ensure_detached();
        event_loop.exit();
    }

    fn ensure_detached(&mut self) {
        if let Some(mut watcher) = self.theme_watcher.take() {
            watcher.shutdown();
        }
        if self.attached {
            self.surface.on_detach();
            self.attached = false;
        }
    }
}

impl ApplicationHandler<RunnerEvent> for SurfaceRunner {
    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        if matches!(cause, StartCause::ResumeTimeReached { .. }) {
            self.maybe_fire_timers(event_loop);
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.renderer.is_some() {
            return;
        }
        let (w, h) = self.initial_size;
        let (min_w, min_h) = self.desc.min_size;
        let attrs = Window::default_attributes()
            .with_title(&self.desc.title)
            .with_inner_size(LogicalSize::new(f64::from(w), f64::from(h)))
            .with_min_inner_size(LogicalSize::new(f64::from(min_w), f64::from(min_h)));

        #[cfg(target_os = "linux")]
        let attrs = {
            use winit::platform::wayland::WindowAttributesExtWayland;
            use winit::platform::x11::WindowAttributesExtX11;
            let id = &self.desc.app_id;
            let attrs = WindowAttributesExtWayland::with_name(attrs, id, id);
            WindowAttributesExtX11::with_name(attrs, id, id)
        };

        let window = match event_loop.create_window(attrs) {
            Ok(win) => Arc::new(win),
            Err(e) => {
                self.startup_error = Some(anyhow!("failed to create window: {e}"));
                event_loop.exit();
                return;
            }
        };
        window.set_ime_allowed(true);

        let initial_theme = self.theme_state.tokens().clone();
        match WindowRenderer::new(
            window,
            self.active_font.0.as_deref(),
            self.active_font.1.as_deref(),
            self.active_font.2,
            initial_theme,
        ) {
            Ok((renderer, aspect)) => {
                if let Some(a) = aspect {
                    let _ = self.theme_state.set_char_aspect(a);
                }
                self.env.metrics = SurfaceMetrics::new(
                    renderer.logical_size.0,
                    renderer.logical_size.1,
                    renderer.scale_factor,
                );
                self.env.font =
                    renderer.font_metrics(self.metrics_gen, self.theme_state.tokens().font_px);
                self.sync_env_theme();
                self.renderer = Some(renderer);

                let wake = WakeHandle::new(ProxyWakeSink(self.proxy.clone()));
                let step = self.surface.on_attach(&self.env, wake);
                self.attached = true;
                self.handle_step(event_loop, step);
                self.request_redraw();
            }
            Err(e) => {
                self.startup_error = Some(e);
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: RunnerEvent) {
        match event {
            RunnerEvent::SurfaceWake => {
                self.deliver(event_loop, SurfaceEvent::Wake);
            }
            RunnerEvent::DesktopThemeUpdated(base) => {
                self.handle_desktop_theme_update(event_loop, *base);
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => {
                self.deliver(event_loop, SurfaceEvent::CloseRequested);
                // Always exit cleanly on OS window close button.
                self.shutdown(event_loop);
            }
            WindowEvent::Focused(focused) => {
                self.env.focused = focused;
                self.skipped_auto_retries = 0;
                if !focused {
                    self.primary_button_held = false;
                }
                self.deliver(event_loop, SurfaceEvent::Focus { focused });
            }
            WindowEvent::Occluded(occluded) => {
                let visible = !occluded;
                self.skipped_auto_retries = 0;
                if self.env.visible != visible {
                    self.env.visible = visible;
                    self.deliver(event_loop, SurfaceEvent::Visibility { visible });
                    if !visible {
                        self.timer_deadline = None;
                        self.swapchain_retry_at = None;
                        self.last_anim_tick = None;
                        self.last_tick_at = None;
                        event_loop.set_control_flow(ControlFlow::Wait);
                    } else {
                        self.request_redraw();
                    }
                }
            }
            WindowEvent::Resized(new_size) => {
                self.skipped_auto_retries = 0;
                if let Some(r) = self.renderer.as_mut() {
                    r.resize(new_size.width, new_size.height, None);
                    self.env.metrics =
                        SurfaceMetrics::new(r.logical_size.0, r.logical_size.1, r.scale_factor);
                }
                self.configure_serial = self.configure_serial.saturating_add(1);
                self.deliver(
                    event_loop,
                    SurfaceEvent::Configure {
                        serial: self.configure_serial,
                    },
                );
                self.request_redraw();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.skipped_auto_retries = 0;
                if let Some(r) = self.renderer.as_mut() {
                    let sz = r.window.inner_size();
                    r.resize(sz.width, sz.height, Some(scale_factor));
                    self.env.metrics =
                        SurfaceMetrics::new(r.logical_size.0, r.logical_size.1, r.scale_factor);
                }
                self.configure_serial = self.configure_serial.saturating_add(1);
                self.deliver(
                    event_loop,
                    SurfaceEvent::Configure {
                        serial: self.configure_serial,
                    },
                );
                self.request_redraw();
            }
            WindowEvent::ModifiersChanged(mods) => {
                self.modifiers = mods;
            }
            WindowEvent::CursorMoved { position, .. } => {
                let scale = self.renderer.as_ref().map_or(1.0, |r| r.scale_factor);
                let lx = position.x as f32 / scale;
                let ly = position.y as f32 / scale;
                self.cursor_pos = (lx, ly);
                let hit_id = self
                    .last_frame
                    .as_ref()
                    .and_then(|f| f.hit_test(lx, ly))
                    .map(str::to_owned);
                let raw_motion = (self.env.caps.services & service_flags::RAW_POINTER_MOTION) != 0;
                if should_forward_pointer_move(
                    self.primary_button_held,
                    raw_motion,
                    self.last_hovered_hit.as_deref(),
                    hit_id.as_deref(),
                ) {
                    self.last_hovered_hit = hit_id.clone();
                    self.deliver(
                        event_loop,
                        SurfaceEvent::PointerMove {
                            x: lx,
                            y: ly,
                            hit_id,
                            frame_seq: self.frame_seq,
                            mods: self.key_mods(),
                        },
                    );
                }
            }
            WindowEvent::CursorLeft { .. } => {
                self.last_hovered_hit = None;
                self.deliver(event_loop, SurfaceEvent::PointerLeave);
            }
            WindowEvent::MouseInput { state, button, .. } => {
                self.skipped_auto_retries = 0;
                let pressed = state == ElementState::Pressed;
                let surf_btn = map_mouse_button(button);
                if surf_btn == SurfaceButton::Left {
                    self.primary_button_held = pressed;
                }
                let (lx, ly) = self.cursor_pos;
                let hit_id = self
                    .last_frame
                    .as_ref()
                    .and_then(|f| f.hit_test(lx, ly))
                    .map(str::to_owned);
                let click_count = if pressed {
                    self.next_click_count(surf_btn, (lx, ly), Instant::now())
                } else {
                    0
                };
                self.deliver(
                    event_loop,
                    SurfaceEvent::PointerButton {
                        button: surf_btn,
                        pressed,
                        x: lx,
                        y: ly,
                        hit_id,
                        click_count,
                        frame_seq: self.frame_seq,
                        mods: self.key_mods(),
                    },
                );
            }
            WindowEvent::MouseWheel { delta, .. } => {
                self.skipped_auto_retries = 0;
                let scale = self.renderer.as_ref().map_or(1.0, |r| r.scale_factor);
                let (dx, dy, unit) = map_scroll_delta(delta, scale);
                let timestamp_ms = self.boot_instant.elapsed().as_millis() as u64;
                self.deliver(
                    event_loop,
                    SurfaceEvent::Scroll {
                        x: self.cursor_pos.0,
                        y: self.cursor_pos.1,
                        dx,
                        dy,
                        unit,
                        timestamp_ms,
                        mods: self.key_mods(),
                    },
                );
            }
            WindowEvent::KeyboardInput { event, .. } => {
                self.skipped_auto_retries = 0;
                let pressed = event.state == ElementState::Pressed;
                let mods = self.key_mods();
                if pressed
                    && mods.primary()
                    && matches!(&event.logical_key, Key::Character(c) if c.eq_ignore_ascii_case("q"))
                {
                    self.deliver(event_loop, SurfaceEvent::CloseRequested);
                    return;
                }
                let key = map_winit_key(&event.logical_key);
                let code = map_physical_key(event.physical_key);
                let text = if pressed {
                    event.text.map(|t| t.to_string()).filter(|t| !t.is_empty())
                } else {
                    None
                };
                self.deliver(
                    event_loop,
                    SurfaceEvent::Key {
                        key,
                        code,
                        text,
                        pressed,
                        repeat: event.repeat,
                        mods,
                    },
                );
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                self.skipped_auto_retries = 0;
                if text.is_empty() {
                    return;
                }
                let capped = truncate_utf8_bytes(text, MAX_INLINE_TEXT_BYTES);
                self.deliver(event_loop, SurfaceEvent::ImeCommit { text: capped });
            }
            WindowEvent::RedrawRequested => {
                if !self.env.visible || self.shutting_down || !self.attached {
                    return;
                }
                let now = Instant::now();
                // Advance active NextFrame animations before rendering the new frame.
                if let Some(prev) = self.last_anim_tick.take() {
                    let dt_secs = now
                        .saturating_duration_since(prev)
                        .as_secs_f32()
                        .clamp(1e-4, 0.25);
                    let step = self
                        .surface
                        .on_event(SurfaceEvent::Tick { dt_secs }, &self.env);
                    self.handle_step(event_loop, step);
                    if self.shutting_down {
                        return;
                    }
                }

                let synced = {
                    let Some(renderer) = self.renderer.as_mut() else {
                        return;
                    };
                    renderer.sync_surface_size()
                };
                let Some((logical, size_changed)) = synced else {
                    self.last_anim_tick = None;
                    return;
                };
                if size_changed {
                    let sf = self.renderer.as_ref().map_or(1.0, |r| r.scale_factor);
                    self.env.metrics = SurfaceMetrics::new(logical.0, logical.1, sf);
                    self.configure_serial = self.configure_serial.saturating_add(1);
                    let step = self.surface.on_event(
                        SurfaceEvent::Configure {
                            serial: self.configure_serial,
                        },
                        &self.env,
                    );
                    self.handle_step(event_loop, step);
                    if self.shutting_down {
                        return;
                    }
                }

                let frame = self.surface.render(&self.env);
                let outcome = {
                    let Some(renderer) = self.renderer.as_mut() else {
                        return;
                    };
                    renderer.render(&self.env.theme.tokens, self.env.theme.clear_color, &frame)
                };
                self.frame_seq = self.frame_seq.wrapping_add(1);
                let frame_wake = frame.wake;
                self.last_frame = Some(frame);

                match outcome {
                    RenderOutcome::RetryRedraw => {
                        self.swapchain_retry_at = None;
                        self.last_anim_tick = (frame_wake == WakeRequest::NextFrame).then_some(now);
                        self.request_redraw();
                    }
                    RenderOutcome::Occluded => {
                        // Surface is fully covered: do not spin redraws; wait for OS wakeup.
                        self.swapchain_retry_at = None;
                        self.last_anim_tick = None;
                        self.sync_control_flow(event_loop);
                    }
                    RenderOutcome::Skipped => {
                        // Bounded 100ms backoff (capped at MAX_SKIPPED_AUTO_RETRIES) prevents
                        // 100% CPU busy loops and settles permanently failing surfaces to 0 Hz
                        // idle until the next resize, visibility/focus change, or user input.
                        self.last_anim_tick = None;
                        self.swapchain_retry_at =
                            next_skipped_backoff(&mut self.skipped_auto_retries, now);
                        self.sync_control_flow(event_loop);
                    }
                    RenderOutcome::Presented => {
                        self.swapchain_retry_at = None;
                        self.skipped_auto_retries = 0;
                        match frame_wake {
                            WakeRequest::NextFrame if self.env.visible => {
                                self.last_anim_tick = Some(now);
                                self.timer_deadline = None;
                                self.sync_control_flow(event_loop);
                                self.request_redraw();
                            }
                            WakeRequest::AfterMs { ms } if self.env.visible => {
                                self.last_anim_tick = None;
                                let deadline = merge_timer_deadline(self.timer_deadline, now, ms);
                                self.timer_deadline = Some(deadline);
                                self.last_tick_at.get_or_insert(now);
                                self.sync_control_flow(event_loop);
                            }
                            _ => {
                                self.last_anim_tick = None;
                                self.timer_deadline = None;
                                self.last_tick_at = None;
                                self.sync_control_flow(event_loop);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.maybe_fire_timers(event_loop);
    }
}

pub(crate) fn clamp_after_ms(ms: u32) -> Duration {
    Duration::from_millis(u64::from(ms.clamp(MIN_AFTER_MS, MAX_AFTER_MS)))
}

pub(crate) fn merge_timer_deadline(existing: Option<Instant>, now: Instant, ms: u32) -> Instant {
    let candidate = now + clamp_after_ms(ms);
    match existing {
        Some(prev) => prev.min(candidate),
        None => candidate,
    }
}

fn earliest_deadline(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

fn next_skipped_backoff(retries: &mut u8, now: Instant) -> Option<Instant> {
    if *retries < MAX_SKIPPED_AUTO_RETRIES {
        *retries += 1;
        Some(now + SWAPCHAIN_RETRY_BACKOFF)
    } else {
        None
    }
}

pub(crate) fn should_forward_pointer_move(
    primary_button_held: bool,
    raw_pointer_motion: bool,
    prev_hit: Option<&str>,
    next_hit: Option<&str>,
) -> bool {
    primary_button_held || raw_pointer_motion || prev_hit != next_hit
}

pub(crate) fn compute_click_count(
    last_click: Option<(SurfaceButton, (f32, f32), Instant, u8)>,
    button: SurfaceButton,
    pos: (f32, f32),
    now: Instant,
) -> u8 {
    match last_click {
        Some((prev_btn, (px, py), prev_t, prev_count))
            if prev_btn == button
                && now.saturating_duration_since(prev_t) <= DOUBLE_CLICK_WINDOW
                && (pos.0 - px).hypot(pos.1 - py) <= DOUBLE_CLICK_MAX_DIST_PX =>
        {
            prev_count.saturating_add(1).min(3)
        }
        _ => 1,
    }
}

const fn map_mouse_button(button: MouseButton) -> SurfaceButton {
    match button {
        MouseButton::Left => SurfaceButton::Left,
        MouseButton::Right => SurfaceButton::Right,
        MouseButton::Middle => SurfaceButton::Middle,
        MouseButton::Back => SurfaceButton::Other(8),
        MouseButton::Forward => SurfaceButton::Other(9),
        MouseButton::Other(n) => SurfaceButton::Other(n),
    }
}

/// Convert `winit` wheel deltas to universal content-space coordinates (`+dy` = scroll DOWN).
fn map_scroll_delta(delta: MouseScrollDelta, scale_factor: f32) -> (f32, f32, SurfaceScrollUnit) {
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    match delta {
        MouseScrollDelta::PixelDelta(pos) => (
            -(pos.x as f32) / scale,
            -(pos.y as f32) / scale,
            SurfaceScrollUnit::Pixels,
        ),
        MouseScrollDelta::LineDelta(x, y) => (-x, -y, SurfaceScrollUnit::Lines),
    }
}

const fn map_cursor_icon(icon: CursorIcon) -> WinitCursorIcon {
    match icon {
        CursorIcon::Default => WinitCursorIcon::Default,
        CursorIcon::Pointer => WinitCursorIcon::Pointer,
        CursorIcon::Text => WinitCursorIcon::Text,
        CursorIcon::ResizeEw => WinitCursorIcon::EwResize,
        CursorIcon::ResizeNs => WinitCursorIcon::NsResize,
        CursorIcon::Grab => WinitCursorIcon::Grab,
        CursorIcon::Grabbing => WinitCursorIcon::Grabbing,
    }
}

fn map_physical_key(key: PhysicalKey) -> Option<String> {
    match key {
        PhysicalKey::Code(code) => Some(format!("{code:?}")),
        PhysicalKey::Unidentified(_) => None,
    }
}

fn map_winit_key(key: &Key) -> String {
    match key {
        Key::Character(s) => s.to_string(),
        Key::Named(named) => match named {
            NamedKey::Enter => "Enter".to_owned(),
            NamedKey::Escape => "Escape".to_owned(),
            NamedKey::Tab => "Tab".to_owned(),
            NamedKey::Backspace => "Backspace".to_owned(),
            NamedKey::Delete => "Delete".to_owned(),
            NamedKey::Space => " ".to_owned(),
            NamedKey::ArrowUp => "ArrowUp".to_owned(),
            NamedKey::ArrowDown => "ArrowDown".to_owned(),
            NamedKey::ArrowLeft => "ArrowLeft".to_owned(),
            NamedKey::ArrowRight => "ArrowRight".to_owned(),
            NamedKey::Home => "Home".to_owned(),
            NamedKey::End => "End".to_owned(),
            NamedKey::PageUp => "PageUp".to_owned(),
            NamedKey::PageDown => "PageDown".to_owned(),
            NamedKey::Insert => "Insert".to_owned(),
            NamedKey::Shift => "Shift".to_owned(),
            NamedKey::Control => "Control".to_owned(),
            NamedKey::Alt => "Alt".to_owned(),
            NamedKey::Super => "Meta".to_owned(),
            other => format!("{other:?}"),
        },
        Key::Unidentified(_) | Key::Dead(_) => "Unidentified".to_owned(),
    }
}

pub(crate) fn truncate_utf8_bytes(mut s: String, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s
}

#[cfg(test)]
mod tests {
    use winit::dpi::PhysicalPosition;
    use winit::keyboard::{KeyCode, SmolStr};

    use super::*;

    #[test]
    fn winit_key_and_scroll_mappings_match_protocol() {
        assert_eq!(map_winit_key(&Key::Named(NamedKey::Enter)), "Enter");
        assert_eq!(map_winit_key(&Key::Named(NamedKey::Escape)), "Escape");
        assert_eq!(map_winit_key(&Key::Named(NamedKey::Space)), " ");
        assert_eq!(map_winit_key(&Key::Named(NamedKey::ArrowDown)), "ArrowDown");
        assert_eq!(
            map_winit_key(&Key::Character(SmolStr::new_inline("@"))),
            "@"
        );
        assert_eq!(
            map_physical_key(PhysicalKey::Code(KeyCode::KeyQ)).as_deref(),
            Some("KeyQ")
        );

        // Universal sign: winit negative wheel y = scroll downward => positive +dy.
        let (dx, dy, unit) = map_scroll_delta(MouseScrollDelta::LineDelta(0.0, -3.0), 2.0);
        assert_eq!((dx, dy, unit), (0.0, 3.0, SurfaceScrollUnit::Lines));

        let (pdx, pdy, punit) = map_scroll_delta(
            MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, -40.0)),
            2.0,
        );
        assert_eq!((pdx, pdy, punit), (0.0, 20.0, SurfaceScrollUnit::Pixels));
    }

    #[test]
    fn multi_click_and_pointer_motion_gating() {
        let t0 = Instant::now();
        let c1 = compute_click_count(None, SurfaceButton::Left, (100.0, 100.0), t0);
        assert_eq!(c1, 1);
        let c2 = compute_click_count(
            Some((SurfaceButton::Left, (100.0, 100.0), t0, c1)),
            SurfaceButton::Left,
            (103.0, 101.0),
            t0 + Duration::from_millis(120),
        );
        assert_eq!(c2, 2);
        let c3 = compute_click_count(
            Some((
                SurfaceButton::Left,
                (103.0, 101.0),
                t0 + Duration::from_millis(120),
                c2,
            )),
            SurfaceButton::Left,
            (103.0, 101.0),
            t0 + Duration::from_millis(240),
        );
        assert_eq!(c3, 3);
        // Past 360ms resets to 1.
        let c_late = compute_click_count(
            Some((SurfaceButton::Left, (100.0, 100.0), t0, 1)),
            SurfaceButton::Left,
            (100.0, 100.0),
            t0 + Duration::from_millis(400),
        );
        assert_eq!(c_late, 1);
        // Too far away resets to 1.
        let c_far = compute_click_count(
            Some((SurfaceButton::Left, (100.0, 100.0), t0, 1)),
            SurfaceButton::Left,
            (120.0, 100.0),
            t0 + Duration::from_millis(50),
        );
        assert_eq!(c_far, 1);

        // Pointer move forwarding: hover boundary OR dragging OR RAW_POINTER_MOTION.
        assert!(!should_forward_pointer_move(
            false,
            false,
            Some("a"),
            Some("a")
        ));
        assert!(should_forward_pointer_move(
            false,
            false,
            Some("a"),
            Some("b")
        ));
        assert!(should_forward_pointer_move(
            true,
            false,
            Some("a"),
            Some("a")
        ));
        assert!(should_forward_pointer_move(
            false,
            true,
            Some("a"),
            Some("a")
        ));
    }

    #[test]
    fn after_ms_timer_clamps_and_preserves_earlier_deadline_under_continuous_input() {
        assert_eq!(clamp_after_ms(0), Duration::from_millis(1));
        assert_eq!(clamp_after_ms(100), Duration::from_millis(100));
        assert_eq!(clamp_after_ms(999_999), Duration::from_millis(60_000));

        // H1: continuous input re-emitting AfterMs{100} every 8ms must NEVER push out the
        // earlier deadline; a shorter AfterMs{20} pulls it earlier.
        let t0 = Instant::now();
        let d0 = merge_timer_deadline(None, t0, 100);
        let d1 = merge_timer_deadline(Some(d0), t0 + Duration::from_millis(8), 100);
        assert_eq!(
            d1, d0,
            "continuous events must not push out earlier deadline"
        );
        let d2 = merge_timer_deadline(Some(d1), t0 + Duration::from_millis(16), 20);
        assert_eq!(d2, t0 + Duration::from_millis(36));

        assert_eq!(earliest_deadline(Some(d0), Some(d2)), Some(d2));
        assert_eq!(earliest_deadline(Some(d0), None), Some(d0));
        assert_eq!(earliest_deadline(None, Some(d2)), Some(d2));
        assert_eq!(earliest_deadline(None, None), None);

        // Skipped swapchain auto-retries cap at MAX_SKIPPED_AUTO_RETRIES and settle to 0 Hz Idle.
        let mut skipped = 0u8;
        for i in 1..=MAX_SKIPPED_AUTO_RETRIES {
            let at = next_skipped_backoff(&mut skipped, t0);
            assert_eq!(at, Some(t0 + SWAPCHAIN_RETRY_BACKOFF), "attempt {i}");
        }
        assert_eq!(
            next_skipped_backoff(&mut skipped, t0),
            None,
            "permanently failing surface must stop auto-retrying after cap"
        );
    }
}
