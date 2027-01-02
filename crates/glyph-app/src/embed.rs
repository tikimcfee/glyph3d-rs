//! Embedded Glyph3D Stage SurfacePort runner (`--embed`, `--surface-socket`, or auto-embed via
//! `GLYPH_STAGE_SURFACE_SOCKET`).
//!
//! Drives any Layer-1 [`AppSurface`] (and every [`glyph_ui::kit::GlyphApp`] via `KitSurface`) as a
//! native Stage pane with strict 0 Hz idle (`Condvar` wakeup on compositor responses, worker
//! `WakeHandle` signals, desktop theme edits, and `WakeRequest` deadlines), zero-copy macOS Metal
//! `IOSurface` rendering (with GPU-fence release backpressure), and cross-platform 3-slot SHM
//! `FrameRing` support.

mod render;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use glyph_port::frame_ring::{private_runtime_dir, SurfacePortClient, SurfacePortResponse};
use glyph_port::{
    ContentKind, CursorShape, Modifiers as PortModifiers, MouseButton as PortMouseButton,
    PaneCursor, PixelFormat, SurfaceInput, SurfaceMeta,
};
use glyph_ui::{
    service_flags, AppSurface, CursorIcon as UiCursorIcon, DesktopThemeBase, GrantedCapabilities,
    KeyMods, SurfaceAction, SurfaceButton, SurfaceDescriptor, SurfaceEnv, SurfaceEvent,
    SurfaceFrame, SurfaceMetrics, SurfaceScrollUnit, SurfaceStep, ThemeState, WakeHandle,
    WakeRequest, WakeSink,
};
use glyph_wm::SizeConstraints;

use crate::cli::HostCliArgs;
use crate::prefs::{desktop_stage_config_path, save_app_prefs, AppPrefs};
use crate::renderer::resolve_effective_font;
use crate::runner::{
    compute_click_count, load_initial_config, merge_timer_deadline, should_forward_pointer_move,
    truncate_utf8_bytes, ActiveFontSpec, MAX_INLINE_TEXT_BYTES,
};
use crate::theme_watch::DesktopThemeWatcher;

pub use render::{
    effective_render_size, EmbeddedFrameOutput, EmbeddedRenderer, RenderBackend,
    IOSURFACE_POOL_SIZE,
};

/// Target animation cadence (`60 Hz`) when an embedded surface requests `WakeRequest::NextFrame`.
const NEXT_FRAME_INTERVAL: Duration = Duration::from_micros(16_667);

/// Default Stage SurfacePort socket for the `"default"` namespace
/// (`<private_runtime_dir>/glyph-stage-default-surface.sock`).
///
/// # Errors
/// Returns an error if the user's private runtime directory cannot be verified.
pub fn default_stage_surface_socket() -> Result<PathBuf> {
    let dir = private_runtime_dir().map_err(|e| anyhow!(e))?;
    Ok(dir.join("glyph-stage-default-surface.sock"))
}

/// Outcome of an automatic (`GLYPH_STAGE_SURFACE_SOCKET`) embed attempt.
pub enum AutoEmbedOutcome {
    /// Connected to Stage and ran the embedded lifecycle until clean exit.
    Ran,
    /// Socket was unreachable at startup; returns ownership of `surface` so `run_surface` can
    /// fall back cleanly to a standalone native OS window.
    FallbackStandalone {
        surface: Box<dyn AppSurface>,
        reason: String,
    },
}

#[derive(Debug)]
enum EmbedWakeEvent {
    PortMessage,
    SurfaceWake,
    DesktopThemeUpdated(Box<DesktopThemeBase>),
}

#[derive(Default)]
struct EmbedWakeHub {
    queue: Mutex<VecDeque<EmbedWakeEvent>>,
    cv: Condvar,
}

impl EmbedWakeHub {
    fn push(&self, ev: EmbedWakeEvent) {
        let mut q = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Coalesce repeated PortMessage / SurfaceWake notifications so high-frequency bursts
        // never grow the wake queue unboundedly.
        let duplicate = match &ev {
            EmbedWakeEvent::PortMessage => q
                .back()
                .is_some_and(|e| matches!(e, EmbedWakeEvent::PortMessage)),
            EmbedWakeEvent::SurfaceWake => q
                .back()
                .is_some_and(|e| matches!(e, EmbedWakeEvent::SurfaceWake)),
            EmbedWakeEvent::DesktopThemeUpdated(_) => false,
        };
        if !duplicate {
            q.push_back(ev);
        }
        self.cv.notify_one();
    }

    fn drain_nonblocking(&self) -> Vec<EmbedWakeEvent> {
        let mut q = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        q.drain(..).collect()
    }

    fn wait_events(&self, deadline: Option<Instant>) -> Vec<EmbedWakeEvent> {
        let mut q = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if !q.is_empty() {
                return q.drain(..).collect();
            }
            match deadline {
                None => {
                    q = self
                        .cv
                        .wait(q)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                Some(target) => {
                    let Some(rem) = target.checked_duration_since(Instant::now()) else {
                        return Vec::new();
                    };
                    let (guard, wait_res) = self
                        .cv
                        .wait_timeout(q, rem)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    q = guard;
                    if wait_res.timed_out() {
                        return q.drain(..).collect();
                    }
                }
            }
        }
    }
}

struct HubWakeSink(Arc<EmbedWakeHub>);

impl WakeSink for HubWakeSink {
    fn wake(&self) {
        self.0.push(EmbedWakeEvent::SurfaceWake);
    }
}

/// Connect to Stage's SurfacePort at `socket_path` and run `surface` embedded until Stage closes
/// the pane, disconnects, or the app requests close.
///
/// # Errors
/// Returns an error if connecting to `socket_path` or initializing GPU rendering fails.
pub fn run_embedded(
    surface: Box<dyn AppSurface>,
    cli: &HostCliArgs,
    socket_path: &Path,
) -> Result<()> {
    run_embedded_with_options(surface, cli, socket_path, false)
}

/// Like [`run_embedded`], allowing callers/tests to force the cross-platform SHM `FrameRing` path
/// even on macOS Metal.
///
/// # Errors
/// Returns an error if connecting to `socket_path` or initializing GPU rendering fails.
pub fn run_embedded_with_options(
    surface: Box<dyn AppSurface>,
    cli: &HostCliArgs,
    socket_path: &Path,
    force_shm: bool,
) -> Result<()> {
    let hub = Arc::new(EmbedWakeHub::default());
    let desc = surface.describe();
    let initial_size = cli.size.unwrap_or(desc.initial_size);
    let client =
        connect_client(socket_path, &desc, initial_size, force_shm, &hub).map_err(|e| {
            anyhow!(
                "failed connecting to Stage SurfacePort {}: {e}",
                socket_path.display()
            )
        })?;
    run_connected_surface(surface, desc, cli, client, hub, force_shm)
}

/// Attempt auto-embedding via `GLYPH_STAGE_SURFACE_SOCKET`: if the initial SurfacePort socket
/// connection fails (e.g. stale socket after Stage exited), returns
/// [`AutoEmbedOutcome::FallbackStandalone`] with ownership of `surface` intact. Once connected,
/// runs the full embedded lifecycle and returns [`AutoEmbedOutcome::Ran`].
///
/// # Errors
/// Returns an error only if GPU/renderer initialization fails after a live Stage connection has
/// already succeeded.
pub fn try_run_embedded(
    surface: Box<dyn AppSurface>,
    cli: &HostCliArgs,
    socket_path: &Path,
) -> Result<AutoEmbedOutcome> {
    let hub = Arc::new(EmbedWakeHub::default());
    let desc = surface.describe();
    let initial_size = cli.size.unwrap_or(desc.initial_size);
    let client = match connect_client(socket_path, &desc, initial_size, false, &hub) {
        Ok(c) => c,
        Err(reason) => {
            return Ok(AutoEmbedOutcome::FallbackStandalone { surface, reason });
        }
    };
    run_connected_surface(surface, desc, cli, client, hub, false)?;
    Ok(AutoEmbedOutcome::Ran)
}

fn build_surface_meta(desc: &SurfaceDescriptor) -> SurfaceMeta {
    SurfaceMeta {
        title: desc.title.clone(),
        app_id: desc.app_id.clone(),
        kind: ContentKind::ExternalTexture,
        constraints: SizeConstraints {
            min_width: desc.min_size.0.max(1.0),
            min_height: desc.min_size.1.max(1.0),
            ..SizeConstraints::default()
        },
        initial_depth: 0.0,
        takes_key_focus: desc.takes_key_focus,
    }
}

fn connect_client(
    socket_path: &Path,
    desc: &SurfaceDescriptor,
    initial_size: (u32, u32),
    force_shm: bool,
    hub: &Arc<EmbedWakeHub>,
) -> Result<SurfacePortClient, String> {
    let meta = build_surface_meta(desc);
    let (init_w, init_h, _) = effective_render_size(
        (initial_size.0 as f32, initial_size.1 as f32),
        1.0,
        u32::MAX,
    );
    let wake_hub = Arc::clone(hub);
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        wake_hub.push(EmbedWakeEvent::PortMessage);
    });
    let prefer_gpu_only = cfg!(target_os = "macos") && !force_shm;
    if prefer_gpu_only {
        SurfacePortClient::connect_gpu_only_with_wake(
            socket_path,
            meta,
            init_w,
            init_h,
            PixelFormat::Bgra8,
            true,
            wake,
        )
    } else {
        SurfacePortClient::connect_with_wake(
            socket_path,
            meta,
            init_w,
            init_h,
            PixelFormat::Rgba8,
            true,
            wake,
        )
    }
}

fn run_connected_surface(
    surface: Box<dyn AppSurface>,
    desc: SurfaceDescriptor,
    cli: &HostCliArgs,
    client: SurfacePortClient,
    hub: Arc<EmbedWakeHub>,
    force_shm: bool,
) -> Result<()> {
    let (prefs, desktop_bytes, desktop_base) = load_initial_config(&desc, cli);
    let mut theme_state = ThemeState::new(
        desktop_base,
        desc.default_theme.clone(),
        prefs.theme_pref.clone(),
        cli.theme.clone(),
    );
    let active_font: ActiveFontSpec = {
        let (dir, fam, wght) = resolve_effective_font(&prefs, theme_state.desktop_base());
        (dir, fam.map(str::to_owned), wght)
    };
    let (renderer, aspect) = EmbeddedRenderer::new(
        active_font.0.as_deref(),
        active_font.1.as_deref(),
        active_font.2,
        theme_state.tokens().clone(),
        force_shm,
    )?;
    if let Some(a) = aspect {
        let _ = theme_state.set_char_aspect(a);
    }

    let initial_size = cli.size.unwrap_or(desc.initial_size);
    let logical_size = (initial_size.0.max(1) as f32, initial_size.1.max(1) as f32);
    let metrics_gen = 1u32;
    let font_metrics = renderer.font_metrics(metrics_gen, theme_state.tokens().font_px);
    let env = SurfaceEnv {
        metrics: SurfaceMetrics::new(logical_size.0, logical_size.1, 1.0),
        font: font_metrics,
        caps: GrantedCapabilities::local_desktop(&desc.capabilities),
        theme: theme_state.resolved().clone(),
        desktop_theme_name: theme_state.desktop_theme_name().to_owned(),
        theme_pref: theme_state.preference().clone(),
        focused: true,
        visible: true,
    };

    let theme_watcher = if !cli.fixture && cli.theme.is_none() {
        desktop_stage_config_path().map(|stage_path| {
            let watch_hub = Arc::clone(&hub);
            DesktopThemeWatcher::start(stage_path, desktop_bytes, move |updated| {
                watch_hub.push(EmbedWakeEvent::DesktopThemeUpdated(Box::new(updated)));
            })
        })
    } else {
        None
    };

    let mut runner = EmbeddedRunner {
        surface,
        desc,
        prefs,
        fixture: cli.fixture,
        theme_state,
        env,
        client,
        renderer,
        hub,
        theme_watcher,
        active_font,
        logical_size,
        scale_factor: 1.0,
        last_frame: None,
        last_hovered_hit: None,
        cursor_pos: (0.0, 0.0),
        primary_button_held: false,
        last_click: None,
        boot_instant: Instant::now(),
        frame_seq: 0,
        pending_ack: None,
        metrics_gen,
        dirty: true,
        timer_deadline: None,
        anim_next_at: None,
        next_frame_interval: NEXT_FRAME_INTERVAL,
        last_tick_at: None,
        last_anim_tick: None,
        last_cursor: None,
        last_ime_area: None,
        attached: false,
        shutting_down: false,
    };

    let res = runner.run_loop();
    runner.ensure_detached();
    res
}

struct EmbeddedRunner {
    surface: Box<dyn AppSurface>,
    desc: SurfaceDescriptor,
    prefs: AppPrefs,
    fixture: bool,
    theme_state: ThemeState,
    env: SurfaceEnv,
    client: SurfacePortClient,
    renderer: EmbeddedRenderer,
    hub: Arc<EmbedWakeHub>,
    theme_watcher: Option<DesktopThemeWatcher>,
    active_font: ActiveFontSpec,
    logical_size: (f32, f32),
    scale_factor: f32,
    last_frame: Option<SurfaceFrame>,
    last_hovered_hit: Option<String>,
    cursor_pos: (f32, f32),
    primary_button_held: bool,
    last_click: Option<(SurfaceButton, (f32, f32), Instant, u8)>,
    boot_instant: Instant,
    frame_seq: u32,
    pending_ack: Option<u64>,
    metrics_gen: u32,
    dirty: bool,
    timer_deadline: Option<Instant>,
    anim_next_at: Option<Instant>,
    next_frame_interval: Duration,
    last_tick_at: Option<Instant>,
    last_anim_tick: Option<Instant>,
    last_cursor: Option<UiCursorIcon>,
    last_ime_area: Option<[f32; 4]>,
    attached: bool,
    shutting_down: bool,
}

impl EmbeddedRunner {
    fn run_loop(&mut self) -> Result<()> {
        let wake = WakeHandle::new(HubWakeSink(Arc::clone(&self.hub)));
        let step = self.surface.on_attach(&self.env, wake);
        self.attached = true;
        self.handle_step(step);

        // Drain any initial Configure/Focus messages Stage already queued right after Welcome
        // before rendering Frame 1 so we render directly at the tiled pane's real size & DPI.
        self.drain_port_responses();

        while !self.shutting_down {
            let now = Instant::now();
            self.fire_due_timers(now);
            if self.shutting_down {
                break;
            }
            let should_render = self.dirty
                && (self.env.visible || self.frame_seq == 0 || self.pending_ack.is_some());
            if should_render {
                self.render_and_publish()?;
                if self.shutting_down {
                    break;
                }
            }

            // Drain any responses/events that arrived while rendering before going to sleep.
            let pending = self.hub.drain_nonblocking();
            if !pending.is_empty() {
                self.process_wake_events(pending);
                continue;
            }
            if self.client.is_disconnected() {
                self.on_compositor_close();
                break;
            }

            let deadline = self.next_wait_deadline();
            let events = self.hub.wait_events(deadline);
            self.process_wake_events(events);
        }
        Ok(())
    }

    fn next_wait_deadline(&self) -> Option<Instant> {
        if !self.env.visible {
            return None;
        }
        match (self.timer_deadline, self.anim_next_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        }
    }

    fn process_wake_events(&mut self, events: Vec<EmbedWakeEvent>) {
        let mut saw_surface_wake = false;
        let mut saw_port = false;
        let mut latest_theme: Option<DesktopThemeBase> = None;

        for ev in events {
            match ev {
                EmbedWakeEvent::PortMessage => saw_port = true,
                EmbedWakeEvent::SurfaceWake => saw_surface_wake = true,
                EmbedWakeEvent::DesktopThemeUpdated(base) => latest_theme = Some(*base),
            }
        }

        if saw_port {
            self.drain_port_responses();
        }
        if !self.shutting_down && saw_surface_wake {
            self.deliver(SurfaceEvent::Wake);
        }
        if !self.shutting_down {
            if let Some(base) = latest_theme {
                self.handle_desktop_theme_update(base);
            }
        }
        if !self.shutting_down && self.client.is_disconnected() {
            self.on_compositor_close();
        }
    }

    fn drain_port_responses(&mut self) {
        let responses = self.client.poll_responses();
        for resp in responses {
            if self.shutting_down {
                break;
            }
            self.handle_port_response(resp);
        }
        if !self.shutting_down && self.client.is_disconnected() {
            self.on_compositor_close();
        }
    }

    fn handle_port_response(&mut self, resp: SurfacePortResponse) {
        match resp {
            SurfacePortResponse::Welcome { .. } => {}
            SurfacePortResponse::Configure {
                configure,
                scale_factor,
            } => {
                let lw = if configure.width.is_finite() && configure.width > 0.0 {
                    configure.width.round().max(1.0)
                } else {
                    self.logical_size.0
                };
                let lh = if configure.height.is_finite() && configure.height > 0.0 {
                    configure.height.round().max(1.0)
                } else {
                    self.logical_size.1
                };
                if let Some(sf) = scale_factor.filter(|s| s.is_finite() && *s > 0.0) {
                    self.scale_factor = sf.clamp(0.25, 16.0);
                }
                self.logical_size = (lw, lh);
                self.env.metrics = SurfaceMetrics::new(lw, lh, self.scale_factor);
                self.pending_ack = Some(match self.pending_ack {
                    Some(prev) => prev.max(configure.serial.0),
                    None => configure.serial.0,
                });
                self.deliver(SurfaceEvent::Configure {
                    serial: configure.serial.0,
                });
                // Always publish a frame acknowledging Stage's configure serial.
                self.dirty = true;
            }
            SurfacePortResponse::Visibility { visible } => {
                if self.env.visible != visible {
                    self.env.visible = visible;
                    self.deliver(SurfaceEvent::Visibility { visible });
                    if !visible {
                        self.timer_deadline = None;
                        self.anim_next_at = None;
                        self.last_anim_tick = None;
                        self.last_tick_at = None;
                    } else {
                        self.dirty = true;
                    }
                }
            }
            SurfacePortResponse::Focus { focused } => {
                if self.env.focused != focused {
                    self.env.focused = focused;
                    if !focused {
                        self.primary_button_held = false;
                    }
                    self.deliver(SurfaceEvent::Focus { focused });
                }
            }
            SurfacePortResponse::Input { event } => self.handle_port_input(event),
            SurfacePortResponse::GpuFrameReleased {
                iosurface_id,
                serial,
            } => {
                self.renderer.on_gpu_frame_released(iosurface_id, serial);
            }
            SurfacePortResponse::FramePresented { refresh_hz, .. } => {
                if refresh_hz > 0 {
                    let hz = f64::from(refresh_hz.clamp(1, 1000));
                    self.next_frame_interval = Duration::from_secs_f64(1.0 / hz);
                }
            }
            SurfacePortResponse::DismissOverlays => {}
            SurfacePortResponse::CloseRequested => {
                self.on_compositor_close();
            }
            SurfacePortResponse::Error { message } => {
                log::warn!("glyph-app: SurfacePort compositor error: {message}");
                if self.renderer.backend() == RenderBackend::IoSurface
                    && (message.contains("IOSurface") || message.contains("Metal"))
                {
                    log::warn!(
                        "glyph-app: switching embedded surface from IOSurface to SHM fallback"
                    );
                    self.renderer.fallback_to_shm();
                    self.dirty = true;
                }
            }
        }
    }

    fn handle_port_input(&mut self, input: SurfaceInput) {
        match input {
            SurfaceInput::PointerMotion { x, y, mods } => {
                self.cursor_pos = (x, y);
                let hit_id = self
                    .last_frame
                    .as_ref()
                    .and_then(|f| f.hit_test(x, y))
                    .map(str::to_owned);
                let raw_motion = (self.env.caps.services & service_flags::RAW_POINTER_MOTION) != 0;
                if should_forward_pointer_move(
                    self.primary_button_held,
                    raw_motion,
                    self.last_hovered_hit.as_deref(),
                    hit_id.as_deref(),
                ) {
                    self.last_hovered_hit = hit_id.clone();
                    self.deliver(SurfaceEvent::PointerMove {
                        x,
                        y,
                        hit_id,
                        frame_seq: self.frame_seq,
                        mods: map_port_mods(mods),
                    });
                }
            }
            SurfaceInput::PointerLeave => {
                self.last_hovered_hit = None;
                self.deliver(SurfaceEvent::PointerLeave);
            }
            SurfaceInput::PointerButton {
                button,
                pressed,
                x,
                y,
                mods,
            } => {
                self.cursor_pos = (x, y);
                let surf_btn = map_port_button(button);
                if surf_btn == SurfaceButton::Left {
                    self.primary_button_held = pressed;
                }
                let hit_id = self
                    .last_frame
                    .as_ref()
                    .and_then(|f| f.hit_test(x, y))
                    .map(str::to_owned);
                let click_count = if pressed {
                    let now = Instant::now();
                    let count = compute_click_count(self.last_click, surf_btn, (x, y), now);
                    self.last_click = Some((surf_btn, (x, y), now, count));
                    count
                } else {
                    0
                };
                self.deliver(SurfaceEvent::PointerButton {
                    button: surf_btn,
                    pressed,
                    x,
                    y,
                    hit_id,
                    click_count,
                    frame_seq: self.frame_seq,
                    mods: map_port_mods(mods),
                });
            }
            SurfaceInput::Scroll { dx, dy, x, y, mods } => {
                self.cursor_pos = (x, y);
                let timestamp_ms = self.boot_instant.elapsed().as_millis() as u64;
                let (content_dx, content_dy) = map_port_scroll_delta(dx, dy);
                self.deliver(SurfaceEvent::Scroll {
                    x,
                    y,
                    dx: content_dx,
                    dy: content_dy,
                    unit: SurfaceScrollUnit::Lines,
                    timestamp_ms,
                    mods: map_port_mods(mods),
                });
            }
            SurfaceInput::Key {
                key,
                code,
                text,
                pressed,
                repeat,
                mods,
            } => {
                let ui_mods = map_port_mods(mods);
                if pressed && ui_mods.primary() && key.eq_ignore_ascii_case("q") {
                    self.deliver(SurfaceEvent::CloseRequested);
                    return;
                }
                self.deliver(SurfaceEvent::Key {
                    key,
                    code,
                    text: if pressed {
                        text.filter(|t| !t.is_empty())
                    } else {
                        None
                    },
                    pressed,
                    repeat,
                    mods: ui_mods,
                });
            }
            SurfaceInput::Paste(text) => {
                if text.is_empty() {
                    return;
                }
                let capped = truncate_utf8_bytes(text, MAX_INLINE_TEXT_BYTES);
                self.deliver(SurfaceEvent::Paste { text: capped });
            }
            SurfaceInput::ImeCommit { text } => {
                if text.is_empty() {
                    return;
                }
                let capped = truncate_utf8_bytes(text, MAX_INLINE_TEXT_BYTES);
                self.deliver(SurfaceEvent::ImeCommit { text: capped });
            }
            SurfaceInput::ImePreedit { .. } => {}
        }
    }

    fn sync_env_theme(&mut self) {
        self.env.theme = self.theme_state.resolved().clone();
        self.env.desktop_theme_name = self.theme_state.desktop_theme_name().to_owned();
        self.env.theme_pref = self.theme_state.preference().clone();
        self.env.font.base_font_px = self.env.theme.tokens.font_px;
    }

    fn apply_wake_request(&mut self, wake: WakeRequest) {
        if !self.env.visible {
            self.timer_deadline = None;
            self.anim_next_at = None;
            self.last_anim_tick = None;
            self.last_tick_at = None;
            return;
        }
        match wake {
            WakeRequest::Idle => {
                self.timer_deadline = None;
                self.anim_next_at = None;
                self.last_anim_tick = None;
                self.last_tick_at = None;
            }
            WakeRequest::AfterMs { ms } => {
                let now = Instant::now();
                self.timer_deadline = Some(merge_timer_deadline(self.timer_deadline, now, ms));
                self.last_tick_at.get_or_insert(now);
                self.anim_next_at = None;
                self.last_anim_tick = None;
            }
            WakeRequest::NextFrame => {
                let now = Instant::now();
                self.timer_deadline = None;
                self.last_anim_tick.get_or_insert(now);
                self.anim_next_at
                    .get_or_insert(now + self.next_frame_interval);
                self.dirty = true;
            }
        }
    }

    fn handle_step(&mut self, step: SurfaceStep) {
        let mut need_redraw = step.dirty;
        let mut theme_changed = false;

        for action in step.actions {
            match action {
                SurfaceAction::SetTitle { title } => {
                    let _ = self.client.update_meta(Some(title), None);
                }
                SurfaceAction::SetUrgent { urgent } => {
                    let _ = self.client.update_meta(None, Some(urgent));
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
                    self.shutting_down = true;
                    return;
                }
                SurfaceAction::SetCursor { icon } => {
                    if self.last_cursor != Some(icon) {
                        self.last_cursor = Some(icon);
                        let _ = self.client.set_cursor(PaneCursor::Shape {
                            shape: map_ui_cursor_icon(icon),
                        });
                    }
                }
                SurfaceAction::SetImeCursorArea { rect } => {
                    if self.last_ime_area != Some(rect) {
                        self.last_ime_area = Some(rect);
                        let _ = self.client.set_ime_area(rect);
                    }
                }
                SurfaceAction::CopyClipboard { text, primary } => {
                    let _ = self.client.set_clipboard(&text, primary);
                }
                SurfaceAction::OpenUri { .. }
                | SurfaceAction::RegisterShader(_)
                | SurfaceAction::UnregisterShader { .. } => {}
            }
        }

        if theme_changed {
            let follow = self.surface.on_event(SurfaceEvent::ThemeChanged, &self.env);
            self.handle_step(follow);
            need_redraw = true;
        } else {
            self.apply_wake_request(step.wake);
        }

        if need_redraw {
            self.dirty = true;
        }
    }

    fn deliver(&mut self, event: SurfaceEvent) {
        if self.shutting_down || !self.attached {
            return;
        }
        let step = self.surface.on_event(event, &self.env);
        self.handle_step(step);
    }

    fn fire_due_timers(&mut self, now: Instant) {
        if !self.env.visible || self.shutting_down || !self.attached {
            self.timer_deadline = None;
            self.anim_next_at = None;
            self.last_tick_at = None;
            self.last_anim_tick = None;
            return;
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
                self.deliver(SurfaceEvent::Tick { dt_secs });
            }
        }
        if let Some(anim_at) = self.anim_next_at {
            if now >= anim_at {
                self.anim_next_at = None;
                self.dirty = true;
            }
        }
    }

    fn handle_desktop_theme_update(&mut self, updated: DesktopThemeBase) {
        let next_font: ActiveFontSpec = {
            let (dir, fam, wght) = resolve_effective_font(&self.prefs, &updated);
            (dir, fam.map(str::to_owned), wght)
        };
        let font_changed = next_font != self.active_font;
        let mut reloaded_font = false;

        if font_changed {
            if let Some(new_aspect) = self.renderer.reload_font(
                next_font.1.as_deref(),
                next_font.2,
                next_font.0.as_deref(),
            ) {
                self.active_font = next_font;
                self.metrics_gen = self.metrics_gen.saturating_add(1);
                self.env.font = self
                    .renderer
                    .font_metrics(self.metrics_gen, self.theme_state.tokens().font_px);
                let _ = self.theme_state.set_char_aspect(new_aspect);
                self.sync_env_theme();
                reloaded_font = true;
            }
        }

        let theme_changed = self.theme_state.set_desktop_base(updated);
        self.sync_env_theme();

        if reloaded_font {
            self.deliver(SurfaceEvent::FontMetricsChanged);
            self.dirty = true;
        }
        if theme_changed {
            self.deliver(SurfaceEvent::ThemeChanged);
            self.dirty = true;
        }
    }

    fn render_and_publish(&mut self) -> Result<()> {
        if self
            .renderer
            .is_pool_busy(self.logical_size, self.scale_factor)
        {
            // Keep `self.dirty = true` and wait cleanly on `Condvar` until Stage returns a
            // `GpuFrameReleased` response (or resizes) without redundantly ticking or building a
            // frame that cannot yet be rendered.
            self.anim_next_at = None;
            return Ok(());
        }

        let now = Instant::now();
        if let Some(prev) = self.last_anim_tick.take() {
            let dt_secs = now
                .saturating_duration_since(prev)
                .as_secs_f32()
                .clamp(1e-4, 0.25);
            let step = self
                .surface
                .on_event(SurfaceEvent::Tick { dt_secs }, &self.env);
            self.handle_step(step);
            if self.shutting_down {
                return Ok(());
            }
        }

        let frame = self.surface.render(&self.env);
        let output = self.renderer.render(
            self.logical_size,
            self.scale_factor,
            &self.env.theme.tokens,
            self.env.theme.clear_color,
            &frame,
        )?;
        let frame_wake = frame.wake;
        self.last_frame = Some(frame);

        match output {
            EmbeddedFrameOutput::PoolBusy => {
                // Keep `self.dirty = true` and wait cleanly on `Condvar` until Stage returns a
                // `GpuFrameReleased` response (zero busy polling, zero overwrite).
                self.anim_next_at = None;
                return Ok(());
            }
            EmbeddedFrameOutput::IoSurface {
                iosurface_id,
                width,
                height,
                scale_factor,
            } => {
                let ack = self.pending_ack.take();
                match self.client.publish_iosurface_frame_scaled(
                    iosurface_id,
                    width,
                    height,
                    PixelFormat::Bgra8,
                    true,
                    ack,
                    Some(scale_factor),
                ) {
                    Ok(serial) => {
                        self.renderer.mark_iosurface_submitted(iosurface_id, serial);
                    }
                    Err(err) => {
                        log::debug!("glyph-app: publish_iosurface_frame ended: {err}");
                        self.on_compositor_close();
                        return Ok(());
                    }
                }
            }
            EmbeddedFrameOutput::ShmPixels {
                pixels,
                width,
                height,
                scale_factor,
            } => {
                let need_resize = self.client.ring_path().is_none()
                    || self.client.width() != width
                    || self.client.height() != height
                    || self.client.format() != PixelFormat::Rgba8;
                if need_resize {
                    if let Err(err) =
                        self.client
                            .resize_with_format(width, height, PixelFormat::Rgba8, true)
                    {
                        log::debug!("glyph-app: SHM ring resize ended: {err}");
                        self.on_compositor_close();
                        return Ok(());
                    }
                }
                let ack = self.pending_ack.take();
                if let Err(err) = self
                    .client
                    .publish_frame_scaled(&pixels, ack, Some(scale_factor))
                {
                    log::debug!("glyph-app: publish_frame ended: {err}");
                    self.on_compositor_close();
                    return Ok(());
                }
            }
        }

        self.dirty = false;
        self.frame_seq = self.frame_seq.wrapping_add(1);
        match frame_wake {
            WakeRequest::NextFrame if self.env.visible => {
                self.last_anim_tick = Some(now);
                self.anim_next_at = Some(now + self.next_frame_interval);
                self.timer_deadline = None;
            }
            WakeRequest::AfterMs { ms } if self.env.visible => {
                self.last_anim_tick = None;
                self.anim_next_at = None;
                self.timer_deadline = Some(merge_timer_deadline(self.timer_deadline, now, ms));
                self.last_tick_at.get_or_insert(now);
            }
            _ => {
                self.last_anim_tick = None;
                self.anim_next_at = None;
                self.timer_deadline = None;
                self.last_tick_at = None;
            }
        }
        Ok(())
    }

    fn on_compositor_close(&mut self) {
        if self.shutting_down {
            return;
        }
        self.deliver(SurfaceEvent::CloseRequested);
        self.shutting_down = true;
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

const fn map_ui_cursor_icon(icon: UiCursorIcon) -> CursorShape {
    match icon {
        UiCursorIcon::Default => CursorShape::Default,
        UiCursorIcon::Pointer => CursorShape::Pointer,
        UiCursorIcon::Text => CursorShape::Text,
        UiCursorIcon::ResizeEw => CursorShape::EwResize,
        UiCursorIcon::ResizeNs => CursorShape::NsResize,
        UiCursorIcon::Grab => CursorShape::Grab,
        UiCursorIcon::Grabbing => CursorShape::Grabbing,
    }
}

const fn map_port_mods(mods: PortModifiers) -> KeyMods {
    KeyMods {
        shift: mods.shift,
        ctrl: mods.ctrl,
        alt: mods.alt,
        super_key: mods.super_key,
    }
}

const fn map_port_button(button: PortMouseButton) -> SurfaceButton {
    match button {
        PortMouseButton::Left => SurfaceButton::Left,
        PortMouseButton::Right => SurfaceButton::Right,
        PortMouseButton::Middle => SurfaceButton::Middle,
        PortMouseButton::Other(n) => SurfaceButton::Other(n),
    }
}

/// Convert Stage's winit-sign `SurfaceInput::Scroll` line deltas (`-dy` = scroll down) into
/// `glyph-ui`'s content-space `SurfaceEvent::Scroll` convention (`+dy` = scroll down).
const fn map_port_scroll_delta(dx: f32, dy: f32) -> (f32, f32) {
    (-dx, -dy)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    use glyph_port::frame_ring::{ExternalSurfaceEvent, SurfacePortServer};
    use glyph_ui::kit::{
        BuiltFrame, Canvas, FrameCtx, GlyphApp, HostCtx, KeyInput, KeyOutcome, KitSurface,
        LogicalKey, ScrollInput,
    };
    use glyph_ui::Color;
    use glyph_wm::{ConfigureSerial, WindowConfigure, WindowStateFlags};

    use super::*;

    struct PrivateSockDir(PathBuf);

    impl PrivateSockDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(1);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = PathBuf::from(format!("/tmp/ga-emb-{tag}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("mkdir");
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .expect("chmod 0700");
            Self(dir)
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for PrivateSockDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct TestEmbeddedState {
        clicks: Vec<String>,
        keys: Vec<String>,
        scroll_y: f32,
        focus_log: Vec<bool>,
        detached: bool,
    }

    struct TestEmbeddedApp {
        shared: Arc<Mutex<TestEmbeddedState>>,
        accent_red: bool,
        flips: u32,
    }

    impl TestEmbeddedApp {
        fn new(shared: Arc<Mutex<TestEmbeddedState>>) -> Self {
            Self {
                shared,
                accent_red: false,
                flips: 0,
            }
        }
    }

    impl GlyphApp for TestEmbeddedApp {
        type Event = ();
        type Layout = ();

        fn title(&self) -> &str {
            "Embedded Test App"
        }

        fn app_id(&self) -> &str {
            "test.embedded.app"
        }

        fn default_size(&self) -> (u32, u32) {
            (480, 360)
        }

        fn on_click(
            &mut self,
            hit_id: &str,
            _multi_mod: bool,
            _is_double: bool,
            host: &mut HostCtx<()>,
        ) -> bool {
            self.shared.lock().unwrap().clicks.push(hit_id.to_owned());
            if hit_id == "btn:flip" {
                self.accent_red = !self.accent_red;
                self.flips += 1;
                let title = if self.flips == 1 {
                    "Flipped Title".to_owned()
                } else {
                    format!("Flipped Title #{}", self.flips)
                };
                host.push_action(SurfaceAction::SetTitle { title });
            }
            true
        }

        fn on_key(&mut self, key: &KeyInput, _host: &mut HostCtx<()>) -> KeyOutcome {
            if let LogicalKey::Character(c) = &key.logical_key {
                self.shared.lock().unwrap().keys.push(c.clone());
                return KeyOutcome::Handled;
            }
            KeyOutcome::Ignored
        }

        fn on_scroll(
            &mut self,
            _cursor: (f32, f32),
            _hit_id: Option<&str>,
            _mods: KeyMods,
            _layout: Option<&()>,
            delta: ScrollInput,
            _host: &mut HostCtx<()>,
        ) -> bool {
            let dy = match delta {
                ScrollInput::Pixel(px) => px,
                ScrollInput::Line { lines, .. } => lines,
            };
            self.shared.lock().unwrap().scroll_y += dy;
            true
        }

        fn on_focus(&mut self, focused: bool, _host: &mut HostCtx<()>) -> bool {
            self.shared.lock().unwrap().focus_log.push(focused);
            true
        }

        fn on_shutdown(&mut self) {
            self.shared.lock().unwrap().detached = true;
        }

        fn build_frame(&self, ctx: &FrameCtx<'_>) -> BuiltFrame<()> {
            let mut c = Canvas::from_ctx(ctx);
            let bg = if self.accent_red {
                Color::rgb_hex(0xdc2626, 1.0)
            } else {
                Color::rgb_hex(0x2563eb, 1.0)
            };
            c.flat([0.0, 0.0, ctx.viewport.0, ctx.viewport.1], bg, 0.0, 0.0);
            c.button(
                [20.0, 20.0, 140.0, 40.0],
                Some("btn:flip"),
                "Flip",
                glyph_ui::kit::ButtonTone::Subtle,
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
    fn port_input_mappings_preserve_mods_buttons_and_scroll_sign() {
        let mods = map_port_mods(PortModifiers {
            shift: true,
            ctrl: false,
            alt: true,
            super_key: true,
        });
        assert_eq!(
            mods,
            KeyMods {
                shift: true,
                ctrl: false,
                alt: true,
                super_key: true,
            }
        );
        assert_eq!(map_port_button(PortMouseButton::Left), SurfaceButton::Left);
        assert_eq!(
            map_port_button(PortMouseButton::Right),
            SurfaceButton::Right
        );
        assert_eq!(
            map_port_button(PortMouseButton::Middle),
            SurfaceButton::Middle
        );
        assert_eq!(
            map_port_button(PortMouseButton::Other(7)),
            SurfaceButton::Other(7)
        );
        // Stage sends winit-sign negative dy for scroll down; glyph-ui expects positive +dy.
        assert_eq!(map_port_scroll_delta(1.0, -3.0), (-1.0, 3.0));
    }

    #[test]
    fn embedded_runner_shm_end_to_end_configure_input_focus_meta_and_close() {
        let dir = PrivateSockDir::new("shm-e2e");
        let sock = dir.join("surface.sock");
        let server = SurfacePortServer::bind(&sock, Arc::new(|| {})).expect("bind server");

        let shared = Arc::new(Mutex::new(TestEmbeddedState {
            clicks: Vec::new(),
            keys: Vec::new(),
            scroll_y: 0.0,
            focus_log: Vec::new(),
            detached: false,
        }));
        let app = TestEmbeddedApp::new(Arc::clone(&shared));
        let sock_bg = sock.clone();
        let handle = thread::spawn(move || {
            let cli = HostCliArgs::fixture_default();
            let surface = Box::new(KitSurface::with_fixture(app, true));
            run_embedded_with_options(surface, &cli, &sock_bg, true)
        });

        let wait = Duration::from_secs(10);
        let surface_id = match server.recv_event_timeout(wait) {
            Some(ExternalSurfaceEvent::Connected { surface, meta, .. }) => {
                assert_eq!(meta.title, "Embedded Test App");
                assert_eq!(meta.app_id, "test.embedded.app");
                surface
            }
            other => panic!("expected Connected, got {other:?}"),
        };

        // Drain initial frame (480x360 @ 1x) before configuring 520x380 @ 2x.
        match server.recv_event_timeout(wait) {
            Some(ExternalSurfaceEvent::Frame { frame, .. }) => {
                assert_eq!((frame.width, frame.height), (480, 360));
            }
            other => panic!("expected initial 480x360 Frame, got {other:?}"),
        }

        // Send Configure (520x380 @ 2.0x) -> expect 1040x760 frame acking serial 7 at scale 2.0.
        server.send(
            surface_id,
            SurfacePortResponse::Configure {
                configure: WindowConfigure {
                    serial: ConfigureSerial(7),
                    width: 520.0,
                    height: 380.0,
                    depth: 0.0,
                    flags: WindowStateFlags::default(),
                },
                scale_factor: Some(2.0),
            },
        );
        loop {
            match server.recv_event_timeout(wait).expect("resized frame") {
                ExternalSurfaceEvent::Frame {
                    frame,
                    ack_configure: Some(7),
                    scale_factor: Some(sf),
                    ..
                } => {
                    assert_eq!((frame.width, frame.height), (1040, 760));
                    assert!((sf - 2.0).abs() < 1e-4);
                    // Background pixel at bottom-right should be blue (#2563eb).
                    let idx = ((700 * 1040 + 900) * 4) as usize;
                    assert!(
                        frame.data[idx + 2] > 200 && frame.data[idx] < 70,
                        "expected blue bg pixel, got {:?}",
                        &frame.data[idx..idx + 4]
                    );
                    break;
                }
                ExternalSurfaceEvent::Frame { .. } => continue,
                other => panic!("unexpected event waiting for resized frame: {other:?}"),
            }
        }

        // Route pointer click on `btn:flip` (logical 50, 35), key `x`, scroll down (`dy = -4.0`), and focus false.
        server.send(
            surface_id,
            SurfacePortResponse::Input {
                event: SurfaceInput::PointerButton {
                    button: PortMouseButton::Left,
                    pressed: true,
                    x: 50.0,
                    y: 35.0,
                    mods: PortModifiers::default(),
                },
            },
        );
        server.send(
            surface_id,
            SurfacePortResponse::Input {
                event: SurfaceInput::PointerButton {
                    button: PortMouseButton::Left,
                    pressed: false,
                    x: 50.0,
                    y: 35.0,
                    mods: PortModifiers::default(),
                },
            },
        );
        server.send(
            surface_id,
            SurfacePortResponse::Input {
                event: SurfaceInput::Key {
                    key: "x".to_owned(),
                    code: Some("KeyX".to_owned()),
                    text: Some("x".to_owned()),
                    pressed: true,
                    repeat: false,
                    mods: PortModifiers::default(),
                },
            },
        );
        server.send(
            surface_id,
            SurfacePortResponse::Input {
                event: SurfaceInput::Scroll {
                    dx: 0.0,
                    dy: -4.0,
                    x: 200.0,
                    y: 200.0,
                    mods: PortModifiers::default(),
                },
            },
        );
        server.send(surface_id, SurfacePortResponse::Focus { focused: false });

        // Wait until title update ("Flipped Title") AND red frame arrive.
        let mut saw_title = false;
        let mut saw_red = false;
        while !(saw_title && saw_red) {
            match server.recv_event_timeout(wait).expect("interaction event") {
                ExternalSurfaceEvent::MetaUpdated { title, .. }
                    if title.as_deref() == Some("Flipped Title") =>
                {
                    saw_title = true;
                }
                ExternalSurfaceEvent::Frame { frame, .. } => {
                    let idx = ((700 * 1040 + 900) * 4) as usize;
                    if frame.data[idx] > 180 && frame.data[idx + 2] < 70 {
                        saw_red = true;
                    }
                }
                _ => {}
            }
        }

        // Send CloseRequested -> runner must detach and exit cleanly.
        server.send(surface_id, SurfacePortResponse::CloseRequested);
        handle
            .join()
            .expect("embedded thread join")
            .expect("embedded runner exited cleanly");

        let st = shared.lock().unwrap();
        assert_eq!(st.clicks, vec!["btn:flip"]);
        assert_eq!(st.keys, vec!["x"]);
        assert!((st.scroll_y - 4.0).abs() < 1e-4, "scroll_y={}", st.scroll_y);
        assert_eq!(st.focus_log, vec![false]);
        assert!(st.detached, "on_shutdown must run on CloseRequested");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn embedded_runner_macos_iosurface_end_to_end_and_disconnect_exit() {
        let dir = PrivateSockDir::new("ios-e2e");
        let sock = dir.join("surface.sock");
        let server = SurfacePortServer::bind(&sock, Arc::new(|| {})).expect("bind server");

        let shared = Arc::new(Mutex::new(TestEmbeddedState {
            clicks: Vec::new(),
            keys: Vec::new(),
            scroll_y: 0.0,
            focus_log: Vec::new(),
            detached: false,
        }));
        let app = TestEmbeddedApp::new(Arc::clone(&shared));
        let sock_bg = sock.clone();
        let handle = thread::spawn(move || {
            let cli = HostCliArgs::fixture_default();
            let surface = Box::new(KitSurface::with_fixture(app, true));
            run_embedded(surface, &cli, &sock_bg)
        });

        let wait = Duration::from_secs(10);
        let surface_id = match server.recv_event_timeout(wait) {
            Some(ExternalSurfaceEvent::Connected { surface, .. }) => surface,
            other => panic!("expected Connected, got {other:?}"),
        };

        // Expect zero-copy GpuFrame (IOSurface) on macOS Metal!
        let (first_id, first_serial) = match server.recv_event_timeout(wait) {
            Some(ExternalSurfaceEvent::GpuFrame {
                handle:
                    glyph_port::GpuSurfaceHandle::IoSurface {
                        iosurface_id,
                        width: 480,
                        height: 360,
                        format: PixelFormat::Bgra8,
                        premultiplied: true,
                    },
                serial,
                ..
            }) => (iosurface_id, serial),
            other => panic!("expected macOS GpuFrame, got {other:?}"),
        };
        assert_ne!(first_id, 0);

        // Configure 600x400 @ 2.0x -> expect 1200x800 IOSurface acking serial 11.
        server.send(
            surface_id,
            SurfacePortResponse::Configure {
                configure: WindowConfigure {
                    serial: ConfigureSerial(11),
                    width: 600.0,
                    height: 400.0,
                    depth: 0.0,
                    flags: WindowStateFlags::default(),
                },
                scale_factor: Some(2.0),
            },
        );
        // Release first IOSurface.
        server.send(
            surface_id,
            SurfacePortResponse::GpuFrameReleased {
                iosurface_id: first_id,
                serial: first_serial,
            },
        );

        loop {
            match server.recv_event_timeout(wait).expect("resized gpu frame") {
                ExternalSurfaceEvent::GpuFrame {
                    handle:
                        glyph_port::GpuSurfaceHandle::IoSurface {
                            iosurface_id,
                            width,
                            height,
                            ..
                        },
                    ack_configure: Some(11),
                    scale_factor: Some(sf),
                    ..
                } => {
                    assert_ne!(iosurface_id, 0);
                    assert_eq!((width, height), (1200, 800));
                    assert!((sf - 2.0).abs() < 1e-4);
                    break;
                }
                ExternalSurfaceEvent::GpuFrame { .. } => continue,
                other => panic!("unexpected event waiting for resized GpuFrame: {other:?}"),
            }
        }

        // Disconnect server -> runner must detach and exit cleanly.
        server.disconnect(surface_id);
        handle
            .join()
            .expect("embedded thread join")
            .expect("embedded runner exited cleanly on disconnect");
        assert!(shared.lock().unwrap().detached);
    }

    #[test]
    fn try_run_embedded_falls_back_cleanly_when_auto_socket_is_missing() {
        let dir = PrivateSockDir::new("auto-fallback");
        let missing = dir.join("does-not-exist.sock");
        let shared = Arc::new(Mutex::new(TestEmbeddedState {
            clicks: Vec::new(),
            keys: Vec::new(),
            scroll_y: 0.0,
            focus_log: Vec::new(),
            detached: false,
        }));
        let app = TestEmbeddedApp::new(shared);
        let cli = HostCliArgs::fixture_default();
        let surface = Box::new(KitSurface::with_fixture(app, true));
        match try_run_embedded(surface, &cli, &missing).expect("auto embed outcome") {
            AutoEmbedOutcome::FallbackStandalone { reason, .. } => {
                assert!(!reason.is_empty());
            }
            AutoEmbedOutcome::Ran => panic!("missing socket should fall back to standalone"),
        }
    }

    #[test]
    fn visibility_false_pauses_non_configure_redraws_and_resumes_on_visible_true() {
        let dir = PrivateSockDir::new("vis-pause");
        let sock = dir.join("surface.sock");
        let server = SurfacePortServer::bind(&sock, Arc::new(|| {})).expect("bind server");

        let shared = Arc::new(Mutex::new(TestEmbeddedState {
            clicks: Vec::new(),
            keys: Vec::new(),
            scroll_y: 0.0,
            focus_log: Vec::new(),
            detached: false,
        }));
        let app = TestEmbeddedApp::new(Arc::clone(&shared));
        let sock_bg = sock.clone();
        let handle = thread::spawn(move || {
            let cli = HostCliArgs::fixture_default();
            let surface = Box::new(KitSurface::with_fixture(app, true));
            run_embedded_with_options(surface, &cli, &sock_bg, true)
        });

        let wait = Duration::from_secs(10);
        let surface_id = match server.recv_event_timeout(wait) {
            Some(ExternalSurfaceEvent::Connected { surface, .. }) => surface,
            other => panic!("expected Connected, got {other:?}"),
        };
        // Drain initial frame.
        match server.recv_event_timeout(wait) {
            Some(ExternalSurfaceEvent::Frame { .. }) => {}
            other => panic!("expected initial Frame, got {other:?}"),
        }

        let send_flip_click = |srv: &SurfacePortServer, sid: glyph_wm::SurfaceId| {
            srv.send(
                sid,
                SurfacePortResponse::Input {
                    event: SurfaceInput::PointerButton {
                        button: PortMouseButton::Left,
                        pressed: true,
                        x: 50.0,
                        y: 35.0,
                        mods: PortModifiers::default(),
                    },
                },
            );
            srv.send(
                sid,
                SurfacePortResponse::Input {
                    event: SurfaceInput::PointerButton {
                        button: PortMouseButton::Left,
                        pressed: false,
                        x: 50.0,
                        y: 35.0,
                        mods: PortModifiers::default(),
                    },
                },
            );
        };

        // Hide the surface, then drive two sequential clicks waiting for each `MetaUpdated`.
        // Because `run_loop` always renders before draining the next wake, receiving `MetaUpdated`
        // #2 directly after `MetaUpdated` #1 with no intervening `Frame` deterministically proves
        // hidden clicks did NOT render.
        server.send(
            surface_id,
            SurfacePortResponse::Visibility { visible: false },
        );
        send_flip_click(&server, surface_id);
        match server.recv_event_timeout(wait) {
            Some(ExternalSurfaceEvent::MetaUpdated { title, .. }) => {
                assert_eq!(title.as_deref(), Some("Flipped Title"));
            }
            other => panic!("expected first MetaUpdated while hidden, got {other:?}"),
        }
        send_flip_click(&server, surface_id);
        match server.recv_event_timeout(wait) {
            Some(ExternalSurfaceEvent::MetaUpdated { title, .. }) => {
                assert_eq!(title.as_deref(), Some("Flipped Title #2"));
            }
            other => {
                panic!("expected second MetaUpdated with zero intervening Frame, got {other:?}")
            }
        }

        // An explicit Configure while hidden still acks once so Overview/Workspace previews stay live.
        server.send(
            surface_id,
            SurfacePortResponse::Configure {
                configure: WindowConfigure {
                    serial: ConfigureSerial(9),
                    width: 500.0,
                    height: 340.0,
                    depth: 0.0,
                    flags: WindowStateFlags::default(),
                },
                scale_factor: Some(1.0),
            },
        );
        match server.recv_event_timeout(wait) {
            Some(ExternalSurfaceEvent::Frame {
                frame,
                ack_configure: Some(9),
                ..
            }) => {
                assert_eq!((frame.width, frame.height), (500, 340));
            }
            other => panic!("expected Configure ack Frame while hidden, got {other:?}"),
        }

        // Flip once more (odd count -> red) while still hidden, then send another click to confirm
        // no Frame slips out before Visibility(true) resumes rendering (even count -> blue).
        send_flip_click(&server, surface_id);
        match server.recv_event_timeout(wait) {
            Some(ExternalSurfaceEvent::MetaUpdated { title, .. }) => {
                assert_eq!(title.as_deref(), Some("Flipped Title #3"));
            }
            other => panic!("expected MetaUpdated #3 while hidden, got {other:?}"),
        }
        send_flip_click(&server, surface_id);
        match server.recv_event_timeout(wait) {
            Some(ExternalSurfaceEvent::MetaUpdated { title, .. }) => {
                assert_eq!(title.as_deref(), Some("Flipped Title #4"));
            }
            other => {
                panic!("expected MetaUpdated #4 with zero intervening Frame, got {other:?}")
            }
        }
        server.send(
            surface_id,
            SurfacePortResponse::Visibility { visible: true },
        );
        match server.recv_event_timeout(wait) {
            Some(ExternalSurfaceEvent::Frame { frame, .. }) => {
                let idx = ((300 * 500 + 400) * 4) as usize;
                assert!(
                    frame.data[idx + 2] > 200 && frame.data[idx] < 70,
                    "expected resumed blue frame, got {:?}",
                    &frame.data[idx..idx + 4]
                );
            }
            other => panic!("expected resumed Frame on Visibility(true), got {other:?}"),
        }

        server.send(surface_id, SurfacePortResponse::CloseRequested);
        handle.join().expect("join").expect("clean exit");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_iosurface_pool_backpressure_blocks_after_three_and_recycles_on_release() {
        use std::collections::HashSet;

        let dir = PrivateSockDir::new("ios-recycle");
        let sock = dir.join("surface.sock");
        let server = SurfacePortServer::bind(&sock, Arc::new(|| {})).expect("bind server");

        let shared = Arc::new(Mutex::new(TestEmbeddedState {
            clicks: Vec::new(),
            keys: Vec::new(),
            scroll_y: 0.0,
            focus_log: Vec::new(),
            detached: false,
        }));
        let app = TestEmbeddedApp::new(Arc::clone(&shared));
        let sock_bg = sock.clone();
        let handle = thread::spawn(move || {
            let cli = HostCliArgs::fixture_default();
            let surface = Box::new(KitSurface::with_fixture(app, true));
            run_embedded(surface, &cli, &sock_bg)
        });

        let wait = Duration::from_secs(10);
        let surface_id = match server.recv_event_timeout(wait) {
            Some(ExternalSurfaceEvent::Connected { surface, .. }) => surface,
            other => panic!("expected Connected, got {other:?}"),
        };

        let send_click = |srv: &SurfacePortServer, sid: glyph_wm::SurfaceId| {
            srv.send(
                sid,
                SurfacePortResponse::Input {
                    event: SurfaceInput::PointerButton {
                        button: PortMouseButton::Left,
                        pressed: true,
                        x: 50.0,
                        y: 35.0,
                        mods: PortModifiers::default(),
                    },
                },
            );
            srv.send(
                sid,
                SurfacePortResponse::Input {
                    event: SurfaceInput::PointerButton {
                        button: PortMouseButton::Left,
                        pressed: false,
                        x: 50.0,
                        y: 35.0,
                        mods: PortModifiers::default(),
                    },
                },
            );
        };
        let recv_gpu = |srv: &SurfacePortServer| -> (u32, u64) {
            loop {
                match srv.recv_event_timeout(wait).expect("expected GpuFrame") {
                    ExternalSurfaceEvent::GpuFrame {
                        handle: glyph_port::GpuSurfaceHandle::IoSurface { iosurface_id, .. },
                        serial,
                        ..
                    } => return (iosurface_id, serial),
                    ExternalSurfaceEvent::MetaUpdated { .. } => continue,
                    other => panic!("unexpected event waiting for GpuFrame: {other:?}"),
                }
            }
        };

        // Lease all 3 slots without releasing.
        let mut leased = Vec::new();
        let mut seen_ids = HashSet::new();
        let f1 = recv_gpu(&server);
        leased.push(f1);
        seen_ids.insert(f1.0);
        for _ in 0..2 {
            send_click(&server, surface_id);
            let f = recv_gpu(&server);
            leased.push(f);
            seen_ids.insert(f.0);
        }
        assert_eq!(seen_ids.len(), IOSURFACE_POOL_SIZE);

        // Drive two sequential clicks while all 3 slots are leased: `run_loop` always attempts
        // `render_and_publish()` before draining the next wake, so receiving `MetaUpdated` #4
        // right after `MetaUpdated` #3 with zero intervening `GpuFrame` deterministically proves
        // the runner parked on `PoolBusy` without overwriting any leased slot.
        send_click(&server, surface_id);
        match server.recv_event_timeout(wait) {
            Some(ExternalSurfaceEvent::MetaUpdated { title, .. }) => {
                assert_eq!(title.as_deref(), Some("Flipped Title #3"));
            }
            other => panic!("expected MetaUpdated #3 while pool busy, got {other:?}"),
        }
        send_click(&server, surface_id);
        match server.recv_event_timeout(wait) {
            Some(ExternalSurfaceEvent::MetaUpdated { title, .. }) => {
                assert_eq!(title.as_deref(), Some("Flipped Title #4"));
            }
            other => panic!(
                "expected MetaUpdated #4 with zero intervening GpuFrame while pool busy, got {other:?}"
            ),
        }
        let (rel_id, rel_serial) = leased.remove(0);
        server.send(
            surface_id,
            SurfacePortResponse::GpuFrameReleased {
                iosurface_id: rel_id,
                serial: rel_serial,
            },
        );
        let f4 = recv_gpu(&server);
        assert_eq!(
            f4.0, rel_id,
            "frame 4 must reuse released slot 0 without allocating a 4th IOSurface"
        );
        leased.push(f4);

        // Drive 3 more frames (7 total) releasing oldest each time -> pool stays bounded at 3 IDs.
        for _ in 0..3 {
            let (old_id, old_serial) = leased.remove(0);
            server.send(
                surface_id,
                SurfacePortResponse::GpuFrameReleased {
                    iosurface_id: old_id,
                    serial: old_serial,
                },
            );
            send_click(&server, surface_id);
            let f = recv_gpu(&server);
            assert!(
                seen_ids.contains(&f.0),
                "recycled frame {} must stay within the 3-slot pool {seen_ids:?}",
                f.0
            );
            leased.push(f);
        }

        server.send(surface_id, SurfacePortResponse::CloseRequested);
        handle.join().expect("join").expect("clean exit");
    }

    #[test]
    fn embedded_runner_forwards_cursor_clipboard_ime_area_and_receives_ime_commit() {
        struct SignalSurface {
            ime_commits: Arc<Mutex<Vec<String>>>,
        }

        impl AppSurface for SignalSurface {
            fn describe(&self) -> SurfaceDescriptor {
                SurfaceDescriptor {
                    title: "Signal Test".to_owned(),
                    app_id: "test.signal.app".to_owned(),
                    initial_size: (200, 120),
                    min_size: (100.0, 80.0),
                    takes_key_focus: true,
                    default_theme: glyph_ui::ThemePreference::default(),
                    capabilities: glyph_ui::CapabilityRequest::default(),
                }
            }

            fn on_attach(&mut self, _env: &SurfaceEnv, _wake: WakeHandle) -> SurfaceStep {
                SurfaceStep {
                    dirty: true,
                    wake: WakeRequest::Idle,
                    actions: vec![
                        SurfaceAction::SetCursor {
                            icon: UiCursorIcon::Pointer,
                        },
                        // Duplicate cursor must be deduplicated by EmbeddedRunner.
                        SurfaceAction::SetCursor {
                            icon: UiCursorIcon::Pointer,
                        },
                        SurfaceAction::CopyClipboard {
                            text: "embed-clip".to_owned(),
                            primary: false,
                        },
                        SurfaceAction::SetImeCursorArea {
                            rect: [10.0, 24.0, 2.0, 16.0],
                        },
                        // Duplicate IME rect must be deduplicated by EmbeddedRunner.
                        SurfaceAction::SetImeCursorArea {
                            rect: [10.0, 24.0, 2.0, 16.0],
                        },
                    ],
                }
            }

            fn on_event(&mut self, event: SurfaceEvent, _env: &SurfaceEnv) -> SurfaceStep {
                if let SurfaceEvent::ImeCommit { text } = event {
                    self.ime_commits.lock().unwrap().push(text);
                }
                SurfaceStep::default()
            }

            fn render(&mut self, env: &SurfaceEnv) -> SurfaceFrame {
                let (w, h) = env.metrics.logical_size;
                SurfaceFrame {
                    main: glyph_ui::UiDrawList::new(w, h),
                    overlay: None,
                    clear_color: None,
                    wake: WakeRequest::Idle,
                }
            }

            fn on_detach(&mut self) {}
        }

        let dir = PrivateSockDir::new("wave2-signals");
        let sock = dir.join("surface.sock");
        let server = SurfacePortServer::bind(&sock, Arc::new(|| {})).expect("bind server");
        let ime_commits = Arc::new(Mutex::new(Vec::new()));
        let surface = Box::new(SignalSurface {
            ime_commits: Arc::clone(&ime_commits),
        });
        let sock_bg = sock.clone();
        let handle = thread::spawn(move || {
            let cli = HostCliArgs::fixture_default();
            run_embedded_with_options(surface, &cli, &sock_bg, true)
        });

        let wait = Duration::from_secs(10);
        let surface_id = match server.recv_event_timeout(wait) {
            Some(ExternalSurfaceEvent::Connected { surface, .. }) => surface,
            other => panic!("expected Connected, got {other:?}"),
        };

        let mut cursor_events = Vec::new();
        let mut clip_events = Vec::new();
        let mut ime_events = Vec::new();
        let mut saw_frame = false;
        while !(saw_frame
            && !cursor_events.is_empty()
            && !clip_events.is_empty()
            && !ime_events.is_empty())
        {
            match server.recv_event_timeout(wait).expect("signal event") {
                ExternalSurfaceEvent::CursorChanged { cursor, .. } => cursor_events.push(cursor),
                ExternalSurfaceEvent::ClipboardSet { text, primary, .. } => {
                    clip_events.push((text, primary));
                }
                ExternalSurfaceEvent::ImeAreaSet { rect, .. } => ime_events.push(rect),
                ExternalSurfaceEvent::Frame { .. } => saw_frame = true,
                other => panic!("unexpected event: {other:?}"),
            }
        }
        assert_eq!(
            cursor_events,
            vec![PaneCursor::Shape {
                shape: CursorShape::Pointer
            }]
        );
        assert_eq!(clip_events, vec![("embed-clip".to_owned(), false)]);
        assert_eq!(ime_events, vec![[10.0, 24.0, 2.0, 16.0]]);

        server.send(
            surface_id,
            SurfacePortResponse::FramePresented {
                serial: 1,
                refresh_hz: 120,
            },
        );
        server.send(
            surface_id,
            SurfacePortResponse::Input {
                event: SurfaceInput::ImeCommit {
                    text: "日本語".to_owned(),
                },
            },
        );
        server.send(surface_id, SurfacePortResponse::CloseRequested);
        handle.join().expect("join").expect("clean exit");

        assert_eq!(*ime_commits.lock().unwrap(), vec!["日本語".to_owned()]);
    }
}
