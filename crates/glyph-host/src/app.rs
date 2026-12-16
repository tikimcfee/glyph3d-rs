//! `winit::application::ApplicationHandler` driving `WmState`, live `TerminalProvider`s,
//! live 3D `Scene3DProvider`s, nested Wayland / SHM `FrameRing` / remote pixel surfaces,
//! native `glyph-ui` HUD layer surfaces and command palette, Unix-socket `ControlPort`,
//! smooth camera/strip interpolation, and multi-output `StageCompositor::render`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use glam::Vec2;
use glyph_compose::{
    ComposeFrame, HudLayerDraw, SceneDump, StageCompositor, StageTarget, SurfaceOverlay,
    WindowContent, WindowDraw,
};
use glyph_gpu::gpu::GpuContext;
use glyph_port::{
    CompositorMessage, ControlCommand, ControlResponse, DebugOverlayFlags, ShaderSource,
    StageShaderKind, SurfaceInput, SurfaceMessage, WmEvent,
};
use glyph_ui::{
    build_dock_collapsed_tab, build_dock_sidebar_with_capacities, CompiledProbe,
    DockHiddenTerminalEntry, DockSidebarModel, MinimapModel, MinimapWindow, MinimapWorkspace,
    ProbeRule, ProbeSeverity, ProbeStatus, ThemeTokens, TitleBarModel, UiDrawList, UiTemplate,
};
use glyph_wm::{
    CameraProjection, KeyboardInteractivity, LayerAnchor, LayerSurface, LayerSurfaceId, LayerZ,
    NavigationMode, OutputId, Rect2D, SplitPlacement, SurfaceId, WindowId, WindowSpec, WmAction,
    WmEffect, WmState, WorkspaceId,
};
use term_cells::Screen;
use term_session::{DaemonEvent, TermInfo};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, Ime, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{CursorIcon, WindowId as WinitWindowId};

use crate::anim::WindowAnimator;
use crate::camera_framing::{
    compute_fit_all_ortho, compute_fit_all_perspective, compute_ortho_camera,
    compute_perspective_landing, compute_perspective_target, perspective_ortho_equivalent_distance,
};
use crate::clipboard::HostClipboard;
use crate::control_server::{handle_wm_control, ControlServer};
use crate::dock::{
    collect_dock_surfaces, dock_layer_layout, provider_kind_badge,
    sync_output_dock_and_minimap_layers, DockAction, DockController,
};
use crate::drag::{DragController, DragCursorHint};
use crate::fleet_bridge::{match_terminal_to_agent, sanitize_badge_name, status_pill, FleetBridge};
use crate::input::{
    apply_alt_orbit_drag, hit_popup_region, key_event_to_surface_input, mouse_button_from_winit,
    HostKeyCommand, HoverOwner, HudHitRegion, ModifierTracker, PointerRouter, PopupHitRegion,
};
use crate::keybinds::{KeybindAction, KeybindRegistry};
use crate::kill_arm::{ArmedKillState, ArmedKillTarget, KillArmOutcome};
use crate::launcher::{parse_command_line, AppLauncher, ExitedApp, TrackedAppInfo};
use crate::live_config::{
    read_bounded_regular_file, reject_symlink_leaf, save_live_config, ShaderFileChange,
    StageConfigPatch, StageLiveConfig, StageWatchers,
};
use crate::metrics::{
    FramePhases, InspectInputs, InspectTelemetry, StageDiagnostics, StageMetrics,
    NOTICE_ACTION_WARN_COLOR,
};
use crate::palette::{
    expand_tilde_path, parse_palette_hit, running_app_command, CommandPalette, PaletteCommand,
    PaletteOutcome,
};
use crate::plugin::{PluginConfig, PluginFileWatcher, PluginReloadOutcome, UiPluginHost};
use crate::providers::frame_ring::{resolve_surface_socket, RingRoute};
use crate::providers::repo_scene::resolve_default_repo_dir;
use crate::providers::terminal::{nested_wayland_terminal_env, resolve_bus_stream_socket};
use crate::providers::wayland::{wayland_cursor_shape_to_winit, WaylandRoute};
use crate::providers::{
    spawn_remote_tty, ExternalRingProvider, FrameRingManager, HostProvider, ProviderCounts,
    RemoteStreamProvider, Scene3DProvider, TerminalHub, WaylandManager, WaylandSurfaceProvider,
};
use crate::screens::{default_camera_for_viewport, ScreenSet};
use crate::settings::{SettingsOutcome, SettingsTab, SettingsWindow};
use crate::state_store::{
    load_stage_state_detailed, match_restored_windows, quarantine_corrupt_state,
    resolve_state_path, save_stage_state, LoadStateError, StageStateFile, StateAutosave,
    WindowBinding, WindowBindingKind,
};
use crate::{StageModKey, StageOptions};

/// Command palette card size (logical px) and its top offset as a fraction of output height.
const PALETTE_SIZE: (f32, f32) = (560.0, 360.0);
const PALETTE_TOP_FRACTION: f32 = 0.18;

/// Maximum simultaneously installed declarative [`UiTemplate`] HUD cards.
const MAX_LIVE_TEMPLATES: usize = 16;
/// Maximum simultaneously installed live telemetry [`ProbeRule`] predicates.
const MAX_LIVE_PROBES: usize = 32;

struct RegisteredProbe {
    compiled: CompiledProbe,
    active: bool,
    label: String,
    color: [f32; 4],
    trigger_count: u64,
    last_error: Option<String>,
}

/// Gate probe-triggered follow-up redraws per output so a frame caused by a probe can NEVER
/// schedule another probe-caused frame — even with 2+ outputs and parity expressions like
/// `round(total_frames / 2) * 2 == total_frames` whose `active` state flips on every frame.
///
/// When `active_transition && !was_probe_redraw`, EVERY live output in `all_outputs` is marked
/// pending (matching `mark_redraw_all()`), so another output rendering first cannot clear this
/// output's flag.
fn consume_probe_redraw_gate(
    output_id: OutputId,
    active_transition: bool,
    all_outputs: impl IntoIterator<Item = OutputId>,
    probe_redraw_pending: &mut HashSet<OutputId>,
) -> bool {
    let was_probe_redraw = probe_redraw_pending.remove(&output_id);
    if active_transition && !was_probe_redraw {
        probe_redraw_pending.extend(all_outputs);
        true
    } else {
        false
    }
}

/// Evaluate all registered probes against `inspect_json`.
///
/// Returns `(transition_events, active_transition)` where `active_transition` is `true` strictly
/// when at least one probe flipped `active` state (`false -> true` or `true -> false`). Label-only
/// changes (e.g. `{{total_frames}}` or `{{fps}}`) still update `entry.label` for the next natural
/// frame without returning `true`, preventing `render_output -> mark_redraw_all` spin loops.
fn evaluate_probe_map(
    probes: &mut BTreeMap<String, RegisteredProbe>,
    inspect_json: &serde_json::Value,
    theme: &ThemeTokens,
) -> (Vec<WmEvent>, bool) {
    let mut events = Vec::new();
    let mut active_transition = false;
    for (id, entry) in probes.iter_mut() {
        let eval = entry.compiled.evaluate(inspect_json, theme);
        let was_active = entry.active;
        if eval.active && !was_active {
            entry.trigger_count = entry.trigger_count.saturating_add(1);
        }
        if eval.active != was_active {
            events.push(WmEvent::ProbeTriggered {
                id: id.clone(),
                active: eval.active,
                label: eval.label.clone(),
                severity: entry.compiled.rule().severity.as_str().to_owned(),
            });
            active_transition = true;
        }
        entry.active = eval.active;
        entry.label = eval.label;
        entry.color = eval.color;
        entry.last_error = eval.error;
    }
    (events, active_transition)
}

impl RegisteredProbe {
    fn status(&self) -> ProbeStatus {
        ProbeStatus {
            id: self.compiled.rule().id.clone(),
            active: self.active,
            label: self.label.clone(),
            severity: self.compiled.rule().severity,
            trigger_count: self.trigger_count,
            last_error: self.last_error.clone(),
        }
    }
}

#[derive(Clone)]
struct RenderedTemplate {
    id: String,
    layer_id: LayerSurfaceId,
    rect: Rect2D,
    draw_list: UiDrawList,
}

/// Format a concise single-entry diagnostic detail string for an unexpected [`ExitedApp`].
fn format_exited_app_detail(app: &ExitedApp) -> String {
    let mut parts = vec![app.failure_notice()];
    parts.push(format!("pid={}", app.pid));
    parts.push(format!("elapsed={}ms", app.elapsed_ms));
    if let Some(ref path) = app.log_path {
        parts.push(format!("log={}", path.display()));
    }
    if let Some(tail) = app
        .stderr_tail
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let last_line = tail
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or(tail);
        let clipped: String = last_line.chars().take(160).collect();
        parts.push(format!("stderr={clipped}"));
    }
    parts.join(" | ")
}

/// Compact dock/HUD notice pill label for a 3D Repo open error.
fn repo_error_notice_label(err: &str) -> &'static str {
    let lower = err.to_ascii_lowercase();
    if lower.contains("home directory") {
        "REPO ERR: home dir"
    } else if lower.contains("filesystem root") {
        "REPO ERR: root dir"
    } else if lower.contains("preflight limit")
        || lower.contains("refused:")
        || lower.contains("budget")
    {
        "REPO ERR: too large"
    } else if lower.contains("not a directory") {
        "REPO ERR: bad path"
    } else if lower.contains("atlas") || lower.contains("emoji") {
        "REPO ERR: no atlas"
    } else {
        "REPO ERR"
    }
}

fn is_modifier_key_code(code: Option<KeyCode>) -> bool {
    matches!(
        code,
        Some(
            KeyCode::ShiftLeft
                | KeyCode::ShiftRight
                | KeyCode::ControlLeft
                | KeyCode::ControlRight
                | KeyCode::AltLeft
                | KeyCode::AltRight
                | KeyCode::SuperLeft
                | KeyCode::SuperRight
        )
    )
}

static CAPTURE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn resolve_default_live_config_path(
    xdg_config_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if let Some(xdg) = xdg_config_home.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("glyph3d").join("stage.json"));
    }
    if let Some(home) = home.filter(|v| !v.is_empty()) {
        let base = PathBuf::from(home);
        if cfg!(target_os = "macos") {
            return Some(
                base.join("Library")
                    .join("Application Support")
                    .join("glyph3d")
                    .join("stage.json"),
            );
        }
        return Some(base.join(".config").join("glyph3d").join("stage.json"));
    }
    None
}

fn default_live_config_path() -> Option<PathBuf> {
    resolve_default_live_config_path(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

fn read_bounded_shader_file(path: &Path) -> Result<String, String> {
    let bytes = read_bounded_regular_file(path)
        .map_err(|e| format!("failed reading shader {}: {e}", path.display()))?;
    String::from_utf8(bytes)
        .map_err(|e| format!("shader {} is not valid UTF-8: {e}", path.display()))
}

fn verify_capture_target_path(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("capture path cannot be empty".to_owned());
    }
    let Some(base_name) = path.file_name().and_then(|n| n.to_str()) else {
        return Err(format!("invalid capture path {}", path.display()));
    };
    if base_name.is_empty() {
        return Err(format!("invalid capture path {}", path.display()));
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        local_sock::ensure_trusted_output_parent(parent, "capture")?;
    }
    reject_symlink_leaf(path, "capture")
}

fn write_png_atomic(path: &Path, width: u32, height: u32, rgba: Vec<u8>) -> Result<u64, String> {
    verify_capture_target_path(path)?;
    let img = image::RgbaImage::from_raw(width, height, rgba)
        .ok_or_else(|| format!("RGBA readback size mismatch for {width}x{height}"))?;
    let mut encoded = std::io::Cursor::new(Vec::new());
    img.write_to(&mut encoded, image::ImageFormat::Png)
        .map_err(|e| format!("PNG encode failed: {e}"))?;
    let bytes = encoded.into_inner();
    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("invalid capture filename {}", path.display()))?;
    let seq = CAPTURE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_file_name(format!("{base_name}.tmp.{}.{seq}", std::process::id()));
    let write_res: io::Result<()> = (|| {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut f = opts.open(&tmp_path)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!(
            "failed writing temp capture {}: {err}",
            tmp_path.display()
        ));
    }
    if let Err(err) = verify_capture_target_path(path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!(
            "failed committing capture {} -> {}: {err}",
            tmp_path.display(),
            path.display()
        ));
    }
    Ok(bytes.len() as u64)
}

/// Centered rect of the command palette overlay on an output of `viewport` logical size.
#[must_use]
pub fn palette_rect(viewport: (f32, f32)) -> Rect2D {
    let w = PALETTE_SIZE.0.min((viewport.0 - 40.0).max(1.0));
    let h = PALETTE_SIZE.1.min((viewport.1 - 80.0).max(1.0));
    let x = ((viewport.0 - w) * 0.5).max(0.0);
    let y = (viewport.1 * PALETTE_TOP_FRACTION).min((viewport.1 - h).max(0.0));
    Rect2D::new(x, y, w, h)
}

/// Split a `--stage-app` entry into argv (supports shell-style quotes and escapes).
/// Returns an empty `Vec` and logs a warning on syntax error (never launches mangled args).
#[must_use]
pub fn launch_argv(spec: &str) -> Vec<String> {
    match parse_command_line(spec) {
        Ok(argv) => argv,
        Err(err) => {
            log::warn!("glyph-host: invalid --stage-app command line {spec:?}: {err}");
            Vec::new()
        }
    }
}

/// User events waking the `winit` event loop from background threads (zero polling).
#[derive(Debug)]
pub enum HostUserEvent {
    Wake,
}

#[derive(Clone, Copy, Debug)]
struct OutputHudIds {
    dock: LayerSurfaceId,
    minimap: LayerSurfaceId,
}

struct PreparedWindow {
    id: WindowId,
    transform: glyph_wm::Transform3D,
    bounds: glyph_wm::Bounds3D,
    clip: Option<glyph_wm::ClipBox>,
    focused: bool,
    urgent: bool,
    kill_arm_progress: f32,
    fullscreen: bool,
    opacity: f32,
    title_bar: UiDrawList,
    screen: Option<(Arc<Screen>, (f32, f32))>,
    texture: Option<glyph_port::ExternalTextureDesc>,
    src_rect: Option<[f32; 4]>,
    overlays: Vec<SurfaceOverlay>,
    label: String,
}

/// Top-level `glyph-host` multi-output compositor application.
pub struct StageApp {
    opts: StageOptions,
    proxy: EventLoopProxy<HostUserEvent>,
    gpu: Option<GpuContext>,
    compositor: Option<StageCompositor>,
    // Declared before `screens` so any Wayland clipboard drops before its display window.
    clipboard: Option<HostClipboard>,
    screens: ScreenSet,
    wm: WmState,
    animator: WindowAnimator,
    drag: DragController,
    dock: DockController,
    dock_config_from_explicit_config: bool,
    dock_surface_bounds: HashMap<OutputId, (usize, usize)>,
    dock_hidden_bounds: HashMap<OutputId, (usize, usize)>,
    kill_arm: ArmedKillState,
    cached_termd_list: Vec<TermInfo>,
    /// Local `termd_id`s currently being permanently killed so `WmEffect::CloseSurface` does not
    /// log a hide or flash them in `HIDDEN` before the async `send_kill` finishes in `g3d-termd`.
    pending_kill_termd_ids: HashSet<String>,
    autosave: StateAutosave,
    state_path: PathBuf,
    config_path: Option<PathBuf>,
    live_config: StageLiveConfig,
    config_gen: u64,
    shader_gen: u64,
    shader_errors: BTreeMap<StageShaderKind, String>,
    config_error: Option<String>,
    /// Why the config file on disk was rejected when last loaded; while set, persisting live
    /// config must not replace that file (see [`save_config_unless_rejected`]).
    config_file_rejected: Option<String>,
    watchers: StageWatchers,
    ui_plugins: UiPluginHost,
    plugin_watcher: Option<PluginFileWatcher>,
    templates: BTreeMap<String, (LayerSurfaceId, UiTemplate)>,
    template_draws: HashMap<OutputId, Vec<RenderedTemplate>>,
    template_pointer_captured: bool,
    probes: BTreeMap<String, RegisteredProbe>,
    probe_redraw_pending: HashSet<OutputId>,
    debug_overlay: DebugOverlayFlags,
    env_profile_enabled: bool,
    theme: ThemeTokens,
    terminal_hub: Option<TerminalHub>,
    providers: HashMap<SurfaceId, HostProvider>,
    control_server: Option<ControlServer>,
    output_huds: HashMap<OutputId, OutputHudIds>,
    hud_hit_regions: HashMap<OutputId, Vec<HudHitRegion>>,
    perf_hud_layer: LayerSurfaceId,
    perf_hud_draws: HashMap<OutputId, UiDrawList>,
    perf_hud_pointer_captured: bool,
    last_scene_dumps: HashMap<OutputId, SceneDump>,
    last_tick_phase_ms: f64,
    last_providers_phase_ms: f64,
    last_output_frame_at: HashMap<OutputId, Instant>,
    output_continuous_frame: HashMap<OutputId, bool>,
    prev_control_flow_poll: bool,
    had_window_event: bool,
    window_titlebars: HashMap<WindowId, UiDrawList>,
    pointer_router: PointerRouter,
    wayland: WaylandManager,
    wayland_cursors: HashMap<glyph_wayland::ClientId, CursorIcon>,
    last_cursor: HashMap<OutputId, CursorIcon>,
    /// Previously displayed DMA-BUFs waiting to be attached to `queue.on_submitted_work_done`.
    pending_gpu_releases: Vec<(glyph_wayland::SurfaceKey, u32, u64)>,
    /// DMA-BUFs whose GPU submission has completed, ready to send `WaylandCommand::BufferDone`.
    completed_gpu_releases: Arc<Mutex<Vec<(glyph_wayland::SurfaceKey, u32, u64)>>>,
    /// Number of in-flight `queue.on_submitted_work_done` callbacks awaiting `device.poll`.
    in_flight_gpu_callbacks: Arc<AtomicUsize>,
    frame_ring: Option<FrameRingManager>,
    palette: CommandPalette,
    palette_layer: LayerSurfaceId,
    wm_mod_cli_override: Option<StageModKey>,
    keybinds: KeybindRegistry,
    settings: SettingsWindow,
    settings_layer: LayerSurfaceId,
    launcher: AppLauncher,
    metrics: StageMetrics,
    diagnostics: StageDiagnostics,
    fleet: FleetBridge,
    fleet_dirty: Arc<AtomicBool>,
    /// Keys whose press the host consumed (WM binding or palette): their release is consumed too.
    swallowed_keys: HashSet<KeyCode>,
    modifiers: ModifierTracker,
    cursor_pos: HashMap<WinitWindowId, Vec2>,
    pointer_output: Option<OutputId>,
    left_mouse_down: bool,
    alt_orbit_drag: Option<(OutputId, Vec2)>,
    /// Outputs whose 3D perspective orbit/distance was manually adjusted (`Alt+drag` / `Alt+scroll`)
    /// so `step_animations` preserves the user's angle/distance until `Mod+0` or leaving 3D mode.
    user_orbited_3d: HashSet<OutputId>,
    next_surface_id: u64,
    next_texture_id: u64,
    next_layer_id: u64,
    next_output_index: usize,
    start_time: Instant,
    last_tick: Instant,
    booted: bool,
    shutting_down: bool,
    persist_disabled: bool,
    pending_add_output: bool,
    boot_error: Option<String>,
}

impl StageApp {
    #[must_use]
    pub fn new(opts: StageOptions, proxy: EventLoopProxy<HostUserEvent>) -> Self {
        let now = Instant::now();
        let palette = CommandPalette::new(opts.wm_mod);
        let wm_mod_cli_override = opts.wm_mod_explicit.then_some(opts.wm_mod);
        let keybinds = KeybindRegistry::default_for(opts.wm_mod);
        let state_path = resolve_state_path(opts.state_path.as_deref(), &opts.termd_ns);
        let config_path = opts.config_path.clone().or_else(default_live_config_path);
        let diagnostics =
            StageDiagnostics::new(opts.log_path.as_ref().map(|p| p.display().to_string()));
        let ui_plugins = UiPluginHost::new(PluginConfig {
            enabled: opts.dev_plugins,
            allow_dir: opts.plugin_dir.clone(),
            initial_plugin: opts.ui_plugin.clone(),
        });
        Self {
            opts,
            proxy,
            gpu: None,
            compositor: None,
            clipboard: None,
            screens: ScreenSet::new(),
            wm: WmState::new(),
            animator: WindowAnimator::new(),
            drag: DragController::new(),
            dock: DockController::default(),
            dock_config_from_explicit_config: false,
            dock_surface_bounds: HashMap::new(),
            dock_hidden_bounds: HashMap::new(),
            kill_arm: ArmedKillState::new(),
            cached_termd_list: Vec::new(),
            pending_kill_termd_ids: HashSet::new(),
            autosave: StateAutosave::new(),
            state_path,
            config_path,
            live_config: StageLiveConfig::default(),
            config_gen: 0,
            shader_gen: 0,
            shader_errors: BTreeMap::new(),
            config_error: None,
            config_file_rejected: None,
            watchers: StageWatchers::default(),
            ui_plugins,
            plugin_watcher: None,
            templates: BTreeMap::new(),
            template_draws: HashMap::new(),
            template_pointer_captured: false,
            probes: BTreeMap::new(),
            probe_redraw_pending: HashSet::new(),
            debug_overlay: DebugOverlayFlags::default(),
            env_profile_enabled: false,
            theme: ThemeTokens::default(),
            terminal_hub: None,
            providers: HashMap::new(),
            control_server: None,
            output_huds: HashMap::new(),
            hud_hit_regions: HashMap::new(),
            perf_hud_layer: LayerSurfaceId(u64::MAX - 1),
            perf_hud_draws: HashMap::new(),
            perf_hud_pointer_captured: false,
            last_scene_dumps: HashMap::new(),
            last_tick_phase_ms: 0.0,
            last_providers_phase_ms: 0.0,
            last_output_frame_at: HashMap::new(),
            output_continuous_frame: HashMap::new(),
            prev_control_flow_poll: false,
            had_window_event: false,
            window_titlebars: HashMap::new(),
            pointer_router: PointerRouter::new(),
            wayland: WaylandManager::disabled(),
            wayland_cursors: HashMap::new(),
            last_cursor: HashMap::new(),
            pending_gpu_releases: Vec::new(),
            completed_gpu_releases: Arc::new(Mutex::new(Vec::new())),
            in_flight_gpu_callbacks: Arc::new(AtomicUsize::new(0)),
            frame_ring: None,
            palette,
            palette_layer: LayerSurfaceId(u64::MAX),
            wm_mod_cli_override,
            keybinds,
            settings: SettingsWindow::new(),
            settings_layer: LayerSurfaceId(u64::MAX - 2),
            launcher: AppLauncher::with_default_path(),
            metrics: StageMetrics::with_start(now),
            diagnostics,
            fleet: FleetBridge::disabled(),
            fleet_dirty: Arc::new(AtomicBool::new(false)),
            swallowed_keys: HashSet::new(),
            modifiers: ModifierTracker::new(),
            cursor_pos: HashMap::new(),
            pointer_output: None,
            left_mouse_down: false,
            alt_orbit_drag: None,
            user_orbited_3d: HashSet::new(),
            next_surface_id: 1,
            next_texture_id: 1,
            next_layer_id: 1000,
            next_output_index: 1,
            start_time: now,
            last_tick: now,
            booted: false,
            shutting_down: false,
            persist_disabled: false,
            pending_add_output: false,
            boot_error: None,
        }
    }

    fn alloc_surface_id(&mut self) -> SurfaceId {
        let id = SurfaceId(self.next_surface_id);
        self.next_surface_id += 1;
        id
    }

    fn alloc_texture_id(&mut self) -> u64 {
        let id = self.next_texture_id;
        self.next_texture_id += 1;
        id
    }

    fn alloc_layer_id(&mut self) -> LayerSurfaceId {
        let id = LayerSurfaceId(self.next_layer_id);
        self.next_layer_id += 1;
        id
    }

    fn make_wake_fn(&self) -> Arc<dyn Fn() + Send + Sync> {
        let proxy = self.proxy.clone();
        Arc::new(move || {
            let _ = proxy.send_event(HostUserEvent::Wake);
        })
    }

    fn boot(&mut self, event_loop: &ActiveEventLoop) -> Result<(), String> {
        let gpu = pollster::block_on(glyph_gpu::gpu::init(None));
        self.env_profile_enabled = gpu.is_profiler_enabled();
        self.gpu = Some(gpu);

        // Open primary OS output window + initialize StageCompositor on its format.
        let initial_size = (
            self.opts.window_size.0.max(320),
            self.opts.window_size.1.max(240),
        );
        let primary_out = self.add_output_window(event_loop, initial_size)?;

        let format = self
            .screens
            .preferred_format()
            .unwrap_or(wgpu::TextureFormat::Bgra8UnormSrgb);
        let gpu_ref = self.gpu.as_ref().ok_or("GPU context missing after init")?;
        self.compositor = Some(StageCompositor::new(gpu_ref, format));

        if self.opts.initial_perspective {
            self.wm
                .dispatch(WmAction::SetProjection(CameraProjection::Perspective));
            if let Some(screen) = self.screens.get_mut(primary_out) {
                screen.camera.projection = CameraProjection::Perspective;
                screen.target_camera.projection = CameraProjection::Perspective;
            }
        }

        // Bind optional ControlPort Unix socket.
        if let Some(sock_path) = self.opts.control_socket.clone() {
            let wake = self.make_wake_fn();
            match ControlServer::bind(&sock_path, wake) {
                Ok(server) => self.control_server = Some(server),
                Err(err) => {
                    tracing::error!(
                        target: "glyph_host::control",
                        socket = %sock_path.display(),
                        error = %err,
                        "failed starting control server"
                    );
                    self.diagnostics.record(
                        "error",
                        "control",
                        format!("control server bind failed: {err}"),
                    );
                }
            }
        }

        // Bind the out-of-process SHM `FrameRing` SurfacePort.
        match resolve_surface_socket(self.opts.surface_socket.as_deref())
            .and_then(|surface_sock| FrameRingManager::bind(surface_sock, self.make_wake_fn()))
        {
            Ok(ring) => self.frame_ring = Some(ring),
            Err(err) => {
                tracing::warn!(
                    target: "glyph_host::surface_port",
                    error = %err,
                    "SurfacePort unavailable"
                );
                self.diagnostics.record(
                    "warn",
                    "surface_port",
                    format!("SurfacePort unavailable: {err}"),
                );
            }
        }

        // Start the nested Wayland compositor before terminals so they inherit its display.
        let dmabuf_cfg = self
            .gpu
            .as_ref()
            .and_then(StageCompositor::dmabuf_capabilities)
            .map(|caps| glyph_wayland::DmabufConfig {
                main_device: caps.main_device,
                formats: caps.formats,
                render_node: caps.render_node,
            });
        self.wayland = WaylandManager::start_with_dmabuf(
            self.opts.wayland_display.as_deref(),
            initial_size,
            dmabuf_cfg,
            self.make_wake_fn(),
        );
        if let Some(screen) = self.screens.get(primary_out) {
            self.wayland
                .set_output_scale(f64::from(screen.scale_factor));
        }
        let fleet_dirty = Arc::clone(&self.fleet_dirty);
        let fleet_wake = self.make_wake_fn();
        self.fleet = FleetBridge::start(Arc::new(move || {
            fleet_dirty.store(true, Ordering::Release);
            fleet_wake();
        }));
        self.palette =
            CommandPalette::new_with_dmabuf(self.opts.wm_mod, self.wayland.dmabuf_enabled());
        self.palette.refresh_shortcuts(&self.keybinds);
        let cb = HostClipboard::new(event_loop.owned_display_handle(), self.make_wake_fn());
        cb.request_host_sync();
        self.clipboard = Some(cb);
        self.palette_layer = self.alloc_layer_id();
        self.perf_hud_layer = self.alloc_layer_id();
        self.settings_layer = self.alloc_layer_id();

        // Start optional zero-timer file watchers for `--stage-shader-dir` and live config.
        // Always load/watch explicit `--stage-config`, and also load/watch the default config path
        // when it already exists on disk so `PatchConfig --persist` survives restart consistently.
        let watch_cfg_path = if self.opts.config_path.is_some() {
            self.config_path.clone()
        } else {
            self.config_path.clone().filter(|p| p.is_file())
        };
        self.watchers = StageWatchers::start(
            self.opts.shader_dir.clone(),
            watch_cfg_path,
            self.make_wake_fn(),
        );
        if let Some(initial_cfg) = self
            .watchers
            .config
            .as_ref()
            .and_then(|w| w.initial_contents())
        {
            if StageConfigPatch::from_json_str(&initial_cfg)
                .ok()
                .is_some_and(|p| p.dock.is_some())
            {
                self.dock_config_from_explicit_config = true;
            }
            self.apply_watched_config_text(&initial_cfg, true);
        }
        let initial_shaders = self
            .watchers
            .shaders
            .as_ref()
            .map_or_else(Vec::new, |w| w.initial_shaders());
        for (kind, src) in initial_shaders {
            if let Err(err) = self.reload_shader_source(kind, ShaderSource::Inline(src)) {
                log::warn!("glyph-host: initial shader {:?} failed: {err}", kind);
            }
        }
        if self.opts.dev_plugins && self.opts.ui_plugin.is_some() {
            match self.ui_plugins.load_from_path(None) {
                Ok(out) => {
                    log::info!(
                        "glyph-host: loaded initial UI plugin '{}' (gen={}, {:.1} ms)",
                        out.name,
                        out.gen,
                        out.reload_ms
                    );
                }
                Err(err) => {
                    log::warn!("glyph-host: initial UI plugin failed: {err}");
                }
            }
            let wake = self.make_wake_fn();
            self.plugin_watcher =
                PluginFileWatcher::start(self.opts.ui_plugin.as_deref(), move || wake());
        }

        // Load any persisted Stage state BEFORE discovering terminals so hidden/detached PTYs
        // living in `g3d-termd` stay in `HIDDEN` rather than resurrecting onto Workspace 1.
        let preloaded_state = self.load_persisted_state_for_boot();
        let saved_termd_ids: Option<HashSet<String>> = preloaded_state.as_ref().and_then(|saved| {
            (saved.namespace == self.opts.termd_ns).then(|| {
                saved
                    .bindings
                    .iter()
                    .filter_map(|b| match &b.kind {
                        WindowBindingKind::Terminal { termd_id, .. } => Some(termd_id.clone()),
                        _ => None,
                    })
                    .collect()
            })
        });

        // Connect to `g3d-termd` namespace (gracefully falls back offline if not running).
        let wake = self.make_wake_fn();
        let mut hub = TerminalHub::connect(self.opts.termd_ns.clone(), wake);
        if let Some(display) = self.wayland.display() {
            let runtime_dir = self.wayland.runtime_dir();
            hub.set_spawn_env_overrides(nested_wayland_terminal_env(
                display,
                runtime_dir.as_deref(),
            ));
        }
        let mut next_sid = self.next_surface_id;
        let discovery =
            hub.discover_or_spawn_initial_with_state(saved_termd_ids.as_ref(), &mut || {
                let id = SurfaceId(next_sid);
                next_sid += 1;
                id
            });
        self.next_surface_id = next_sid;
        self.cached_termd_list = discovery.listed_terminals;
        self.terminal_hub = Some(hub);

        for provider in discovery.providers {
            self.register_provider_window(HostProvider::Terminal(Box::new(provider)), None);
        }

        // Optionally open an initial 3D Repo window right next to the terminals.
        if let Some(repo_dir) = self.opts.repo_dir.clone() {
            if let Err(err) = self.spawn_repo_scene(repo_dir, None) {
                log::warn!("glyph-host: initial 3D Repo scene unavailable: {err}");
            }
        }

        // Restore persisted workspaces, strip columns, tabs, floating rects, and projection.
        if let Some(saved) = preloaded_state {
            self.apply_persisted_state(primary_out, saved);
        }
        self.animator.snap_all(&self.wm);
        self.autosave.mark_saved();

        self.drain_wm_effects();
        self.sync_output_camera_target(primary_out);
        if let Some(screen) = self.screens.get_mut(primary_out) {
            screen.snap_camera();
        }
        self.screens.mark_redraw_all();
        self.booted = true;

        for spec in self.opts.launch_apps.clone() {
            if let Err(err) = self.launch_wayland_app(&launch_argv(&spec)) {
                log::warn!("glyph-host: --stage-app {spec:?} failed: {err}");
            }
        }
        Ok(())
    }

    fn launch_wayland_app(&mut self, argv: &[String]) -> Result<TrackedAppInfo, String> {
        if let Some(display) = self.wayland.display().map(str::to_owned) {
            let runtime_dir = self.wayland.runtime_dir();
            return self.launcher.spawn_isolated_wayland_app(
                argv,
                &display,
                runtime_dir.as_deref(),
            );
        }
        #[cfg(target_os = "macos")]
        {
            // Note: on macOS, `spawn_native_app` falls back to `open -n -a`, which hands the
            // bundle off to LaunchServices and exits immediately, so the launched GUI app is
            // not tracked or killable through `AppLauncher`'s process registry.
            self.launcher.spawn_native_app(argv)
        }
        #[cfg(not(target_os = "macos"))]
        Err("nested Wayland compositor is not running".to_owned())
    }

    fn reap_tracked_apps(&mut self) {
        let exited = self.launcher.reap();
        if exited.is_empty() {
            return;
        }
        for app in &exited {
            self.on_tracked_app_exited(app);
        }
        if self.palette.is_open() {
            self.hydrate_palette_dynamic();
        }
    }

    fn on_tracked_app_exited(&mut self, app: &ExitedApp) {
        // `AppLauncher::reap` already logged the full exit details (exit code, stderr tail,
        // log path) via `tracing`. Surface unexpected exits into Stage's diagnostics ring buffer
        // and transient HUD notice pill (requesting an immediate redraw).
        if app.is_unexpected_failure() {
            let detail = format_exited_app_detail(app);
            tracing::debug!(
                pid = app.pid,
                notice = %app.failure_notice(),
                "glyph-host: unexpected app exit observed"
            );
            self.record_diagnostic_error("app", app.failure_notice(), detail);
        } else {
            self.diagnostics.record(
                "info",
                "app",
                format!(
                    "app '{}' (pid {}) exited cleanly after {} ms",
                    app.name, app.pid, app.elapsed_ms
                ),
            );
        }
    }

    fn hydrate_palette_dynamic(&mut self) {
        let mut dynamic: Vec<PaletteCommand> = Vec::new();
        let local_host = self.fleet.local_host();
        let agents: Vec<_> = self
            .fleet
            .live_agents()
            .into_iter()
            .filter(|a| match local_host.as_deref() {
                Some(local) if !local.is_empty() => a.host.is_empty() || a.host == local,
                _ => true,
            })
            .collect();
        if !agents.is_empty() {
            dynamic.extend(collect_local_agent_palette_jumps(
                &self.wm,
                &self.providers,
                &agents,
            ));
        }
        for info in self.launcher.list_running() {
            dynamic.push(running_app_command(&info));
        }
        self.palette.set_dynamic_commands(dynamic);
    }

    fn hydrate_palette(&mut self) {
        let apps = self.launcher.ensure_loaded().to_vec();
        self.palette.set_launcher_apps(&apps);
        self.hydrate_palette_dynamic();
        self.fleet.request_refresh();
    }

    fn handle_wayland_toplevel_request(
        &mut self,
        sid: SurfaceId,
        action: glyph_wayland::ToplevelAction,
    ) {
        let Some(&win_id) = self.wm.surface_window.get(&sid) else {
            return;
        };
        match action {
            glyph_wayland::ToplevelAction::Fullscreen(want) => {
                let prev_cfg = self.wm.windows.get(&win_id).and_then(|w| w.configured);
                self.wm.set_window_fullscreen(win_id, want);
                self.mark_state_dirty();
                let new_cfg = self.wm.windows.get(&win_id).and_then(|w| w.configured);
                if new_cfg == prev_cfg {
                    if let Some(HostProvider::Wayland(w)) = self.providers.get_mut(&sid) {
                        w.resend_last_configure();
                    }
                }
            }
            glyph_wayland::ToplevelAction::Maximize(want) => {
                let prev_cfg = self.wm.windows.get(&win_id).and_then(|w| w.configured);
                self.wm.set_window_maximized(win_id, want);
                self.mark_state_dirty();
                let new_cfg = self.wm.windows.get(&win_id).and_then(|w| w.configured);
                if new_cfg == prev_cfg {
                    if let Some(HostProvider::Wayland(w)) = self.providers.get_mut(&sid) {
                        w.resend_last_configure();
                    }
                }
            }
            glyph_wayland::ToplevelAction::Move => {
                if !self.left_mouse_down || self.drag.is_active() {
                    return;
                }
                if !matches!(
                    self.pointer_router.hovered(),
                    Some(HoverOwner::WindowSurface(hover_win, hover_sid))
                        if hover_win == win_id && hover_sid == sid
                ) {
                    return;
                }
                let Some(output_id) = self.pointer_output else {
                    return;
                };
                let Some(screen) = self.screens.get(output_id) else {
                    return;
                };
                let winit_id = screen.window.id();
                let Some(screen_px) = self.cursor_pos.get(&winit_id).copied() else {
                    return;
                };
                let viewport = screen.logical_size;
                let camera = screen.camera;
                let ev = self
                    .drag
                    .begin_client_move(output_id, win_id, screen_px, viewport, &camera, &self.wm);
                if ev.consumed {
                    self.dismiss_grabbing_popups_except(None);
                    if let Some(leave) = self.pointer_router.clear_hover() {
                        self.route_surface_events(vec![leave]);
                    }
                    for wm_action in ev.actions {
                        self.dispatch_wm_action(wm_action);
                    }
                    self.set_output_cursor(output_id, ev.cursor.to_winit_cursor());
                }
            }
            glyph_wayland::ToplevelAction::Resize { edges } => {
                if !self.left_mouse_down || self.drag.is_active() {
                    return;
                }
                if !matches!(
                    self.pointer_router.hovered(),
                    Some(HoverOwner::WindowSurface(hover_win, hover_sid))
                        if hover_win == win_id && hover_sid == sid
                ) {
                    return;
                }
                let Some(output_id) = self.pointer_output else {
                    return;
                };
                let Some(screen) = self.screens.get(output_id) else {
                    return;
                };
                let winit_id = screen.window.id();
                let Some(screen_px) = self.cursor_pos.get(&winit_id).copied() else {
                    return;
                };
                let ev = self
                    .drag
                    .begin_client_resize(output_id, win_id, edges, screen_px, &self.wm);
                if ev.consumed {
                    self.dismiss_grabbing_popups_except(None);
                    if let Some(leave) = self.pointer_router.clear_hover() {
                        self.route_surface_events(vec![leave]);
                    }
                    for wm_action in ev.actions {
                        self.dispatch_wm_action(wm_action);
                    }
                    self.set_output_cursor(output_id, ev.cursor.to_winit_cursor());
                }
            }
            glyph_wayland::ToplevelAction::Minimize => {
                log::debug!(
                    "glyph-host: ignoring minimize request for window {:?} in spatial strip WM",
                    win_id
                );
            }
            glyph_wayland::ToplevelAction::WindowMenu { .. } => {}
        }
    }

    /// `dest` is `<host>`, `<host>/<ns>` or `<host>/<ns>/<terminal_id>`, dialed through the
    /// local bus's `stream.sock`.
    fn spawn_remote_tty_window(
        &mut self,
        dest: &str,
        command: Option<Vec<String>>,
        title: Option<String>,
    ) -> Result<(WindowId, SurfaceId), String> {
        let stream_sock = resolve_bus_stream_socket(self.fleet.stream_socket());
        let mut next_sid = self.next_surface_id;
        let provider = {
            let hub = self
                .terminal_hub
                .as_mut()
                .ok_or_else(|| "terminal hub not initialized".to_owned())?;
            spawn_remote_tty(
                hub,
                &mut || {
                    let id = SurfaceId(next_sid);
                    next_sid += 1;
                    id
                },
                dest,
                command,
                title,
                stream_sock,
            )?
        };
        self.next_surface_id = next_sid;
        self.register_provider_window(HostProvider::Terminal(Box::new(provider)), None)
            .ok_or_else(|| "no active workspace available to host remote tty".to_owned())
    }

    fn connect_remote_stream(
        &mut self,
        addr: &str,
        title: Option<String>,
    ) -> Result<(WindowId, SurfaceId), String> {
        let sid = self.alloc_surface_id();
        let tex_id = self.alloc_texture_id();
        let provider =
            RemoteStreamProvider::connect(sid, tex_id, addr, title, self.make_wake_fn())?;
        self.register_provider_window(HostProvider::RemoteStream(Box::new(provider)), None)
            .ok_or_else(|| "no active workspace available to host remote stream".to_owned())
    }

    fn load_persisted_state_for_boot(&mut self) -> Option<StageStateFile> {
        match load_stage_state_detailed(&self.state_path) {
            Ok(Some(state)) => Some(state),
            Ok(None) => None,
            Err(LoadStateError::Corrupt { path, detail }) => {
                log::warn!(
                    "glyph-host: persisted state {} is corrupt: {detail}",
                    path.display()
                );
                match quarantine_corrupt_state(&self.state_path) {
                    Ok(backup) => log::warn!(
                        "glyph-host: quarantined corrupt state file to {}",
                        backup.display()
                    ),
                    Err(qerr) => {
                        log::warn!("glyph-host: failed quarantining corrupt state ({qerr}); disabling autosave");
                        self.persist_disabled = true;
                    }
                }
                None
            }
            Err(LoadStateError::UnsupportedVersion { found, path }) => {
                log::warn!(
                    "glyph-host: state file {} uses unsupported version {found}; disabling autosave so it is not overwritten",
                    path.display()
                );
                self.persist_disabled = true;
                None
            }
            Err(LoadStateError::Io { path, detail }) => {
                log::warn!(
                    "glyph-host: could not read state file {} ({detail}); disabling autosave so it is not overwritten",
                    path.display()
                );
                self.persist_disabled = true;
                None
            }
        }
    }

    fn apply_persisted_state(&mut self, primary_out: OutputId, saved: StageStateFile) {
        if saved.namespace != self.opts.termd_ns {
            log::info!(
                "glyph-host: explicit state file namespace {:?} differs from {:?}; applying its layout with matching live windows",
                saved.namespace,
                self.opts.termd_ns
            );
        }

        // Re-open persisted 3D Repo directories if they exist and aren't already open (capped at 4).
        let mut opened_repos: HashSet<PathBuf> = self
            .providers
            .values()
            .filter_map(|p| match p {
                HostProvider::Scene3D(s) => Some(s.repo_dir().to_path_buf()),
                _ => None,
            })
            .collect();
        let mut restored_repo_count = 0usize;
        for binding in &saved.bindings {
            if restored_repo_count >= 4 {
                break;
            }
            if let WindowBindingKind::Repo3D { path, title } = &binding.kind {
                if path.is_dir()
                    && !opened_repos.contains(path)
                    && self
                        .spawn_repo_scene(path.clone(), (!title.is_empty()).then(|| title.clone()))
                        .is_ok()
                {
                    opened_repos.insert(path.clone());
                    restored_repo_count += 1;
                }
            }
        }

        let mut live_terminals = Vec::new();
        let mut live_repos = Vec::new();
        for (&win_id, win) in &self.wm.windows {
            match self.providers.get(&win.surface) {
                Some(HostProvider::Terminal(t)) => {
                    if let Some(tid) = t.termd_id() {
                        live_terminals.push((win_id, tid.to_owned()));
                    }
                }
                Some(HostProvider::Scene3D(s)) => {
                    live_repos.push((win_id, s.repo_dir().to_path_buf()));
                }
                _ => {}
            }
        }

        let remap = match_restored_windows(&saved, &live_terminals, &live_repos);
        if self.wm.restore_snapshot(&saved.wm, &remap) {
            if self.opts.initial_perspective {
                self.wm
                    .dispatch(WmAction::SetProjection(CameraProjection::Perspective));
            }
            self.user_orbited_3d.clear();
            self.sync_output_camera_target(primary_out);
            if let Some(screen) = self.screens.get_mut(primary_out) {
                screen.snap_camera();
            }
            log::info!(
                "glyph-host: restored stage layout from {} ({} matched window(s), {} workspace(s))",
                self.state_path.display(),
                remap.len(),
                self.wm.workspaces.len()
            );
        }
        if !self.dock_config_from_explicit_config {
            if let Some(saved_dock) = saved.dock.clone() {
                if saved_dock.validate().is_ok() {
                    self.dock.set_config(saved_dock);
                    self.sync_dock_layers_all();
                } else {
                    log::warn!(
                        "glyph-host: ignoring invalid persisted dock config in {}",
                        self.state_path.display()
                    );
                }
            }
        }
    }

    fn build_stage_state(&self) -> StageStateFile {
        let mut bindings = Vec::with_capacity(self.wm.windows.len());
        for (&window_id, win) in &self.wm.windows {
            let kind = match self.providers.get(&win.surface) {
                Some(HostProvider::Terminal(t)) => {
                    if let Some(termd_id) = t.termd_id() {
                        WindowBindingKind::Terminal {
                            termd_id: termd_id.to_owned(),
                            title: win.title.clone(),
                        }
                    } else {
                        WindowBindingKind::Ephemeral {
                            app_id: win.app_id.clone(),
                            title: win.title.clone(),
                        }
                    }
                }
                Some(HostProvider::Scene3D(s)) => WindowBindingKind::Repo3D {
                    path: s.repo_dir().to_path_buf(),
                    title: win.title.clone(),
                },
                _ => WindowBindingKind::Ephemeral {
                    app_id: win.app_id.clone(),
                    title: win.title.clone(),
                },
            };
            bindings.push(WindowBinding { window_id, kind });
        }
        StageStateFile::new(&self.opts.termd_ns, self.wm.snapshot(), bindings)
            .with_dock(self.dock.config().clone())
    }

    fn save_state_now(&mut self) {
        if self.shutting_down || self.persist_disabled || self.wm.outputs.is_empty() {
            return;
        }
        self.write_stage_state();
    }

    fn save_state_explicit(&mut self) {
        if self.shutting_down || self.wm.outputs.is_empty() {
            return;
        }
        if self.write_stage_state() {
            self.persist_disabled = false;
        }
    }

    fn write_stage_state(&mut self) -> bool {
        let state = self.build_stage_state();
        match save_stage_state(&self.state_path, &state) {
            Ok(()) => {
                self.autosave.mark_saved();
                log::debug!(
                    "glyph-host: saved stage state to {}",
                    self.state_path.display()
                );
                true
            }
            Err(err) => {
                log::warn!("glyph-host: failed saving stage state: {err}");
                false
            }
        }
    }

    fn mark_state_dirty(&mut self) {
        if self.booted && !self.shutting_down && !self.persist_disabled {
            self.autosave.mark_dirty(Instant::now());
        }
    }

    fn set_output_cursor(&mut self, output_id: OutputId, icon: CursorIcon) {
        if self.last_cursor.get(&output_id).copied() == Some(icon) {
            return;
        }
        if let Some(screen) = self.screens.get(output_id) {
            screen.window.set_cursor(icon);
            self.last_cursor.insert(output_id, icon);
        }
    }

    fn list_ports(&self) -> serde_json::Value {
        let dmabuf_frames: u64 = self
            .providers
            .values()
            .map(HostProvider::dmabuf_frames_presented)
            .sum();
        serde_json::json!({
            "control_socket": self.opts.control_socket.as_ref().map(|p| p.display().to_string()),
            "surface_socket": self
                .frame_ring
                .as_ref()
                .map(|r| r.socket_path().display().to_string()),
            "wayland_display": self.wayland.display(),
            "dmabuf_enabled": self.wayland.dmabuf_enabled(),
            "dmabuf_frames_presented": dmabuf_frames,
            "state_path": self.state_path.display().to_string(),
            "termd_ns": self.opts.termd_ns,
            "providers": ProviderCounts::count(self.providers.values()),
        })
    }

    /// Route nested Wayland server events: new toplevels open windows, the rest reach their
    /// provider.
    fn drain_wayland_events(&mut self) -> bool {
        let events = self.wayland.drain_events();
        if events.is_empty() {
            return false;
        }
        for ev in events {
            match self.wayland.route(ev) {
                WaylandRoute::New { key, title, app_id } => {
                    tracing::info!(
                        client = key.client.0,
                        surface = key.object_id,
                        title = %title,
                        app_id = %app_id,
                        "glyph-host: wayland toplevel opened"
                    );
                    let sid = self.alloc_surface_id();
                    let tex_id = self.alloc_texture_id();
                    let provider = WaylandSurfaceProvider::new(
                        sid,
                        key,
                        tex_id,
                        title,
                        app_id,
                        self.wayland.epoch(),
                    );
                    if self
                        .register_provider_window(HostProvider::Wayland(Box::new(provider)), None)
                        .is_some()
                    {
                        self.wayland.bind(key, sid);
                    } else {
                        tracing::warn!(
                            client = key.client.0,
                            surface = key.object_id,
                            "glyph-host: no workspace for wayland toplevel"
                        );
                        self.wayland
                            .send(glyph_wayland::WaylandCommand::CloseToplevel { surface: key });
                    }
                }
                WaylandRoute::Surface(sid, ev) => {
                    if let Some(HostProvider::Wayland(w)) = self.providers.get_mut(&sid) {
                        w.handle_wayland_event(ev);
                    }
                }
                WaylandRoute::Closed(sids) => {
                    for sid in sids {
                        if let Some(HostProvider::Wayland(w)) = self.providers.get_mut(&sid) {
                            w.mark_closed();
                        }
                    }
                }
                WaylandRoute::SelectionChanged(text) => {
                    if let Some(cb) = self.clipboard.as_mut() {
                        cb.on_guest_selection(text);
                    }
                }
                WaylandRoute::CursorShape(client, shape) => {
                    let icon = wayland_cursor_shape_to_winit(shape);
                    self.wayland_cursors.insert(client, icon);
                    if !self.drag.is_active() {
                        let hovered_matches = matches!(
                            self.pointer_router.hovered(),
                            Some(HoverOwner::WindowSurface(_, sid))
                                if matches!(
                                    self.providers.get(&sid),
                                    Some(HostProvider::Wayland(w)) if w.client_id() == client
                                )
                        );
                        if hovered_matches {
                            if let Some(active_out) = self.wm.seat.active_output {
                                self.set_output_cursor(active_out, icon);
                            }
                        }
                    }
                }
                WaylandRoute::ToplevelRequest(sid, action) => {
                    self.handle_wayland_toplevel_request(sid, action);
                }
                WaylandRoute::ClientConnected { client, pid } => {
                    tracing::info!(
                        client = client.0,
                        pid = ?pid,
                        "glyph-host: wayland client connected"
                    );
                    self.diagnostics.record(
                        "info",
                        "wayland",
                        format!("wayland client {} connected (pid {:?})", client.0, pid),
                    );
                }
                WaylandRoute::ClientError {
                    client,
                    pid,
                    reason,
                } => {
                    tracing::warn!(
                        client = client.0,
                        pid = ?pid,
                        reason = %reason,
                        "glyph-host: wayland client protocol error"
                    );
                    self.record_diagnostic_error(
                        "wayland",
                        format!("WL ERR: client {}", client.0),
                        format!(
                            "wayland client {} (pid {:?}) protocol error: {reason}",
                            client.0, pid
                        ),
                    );
                }
                WaylandRoute::Ignore => {}
            }
        }
        true
    }

    /// Route SurfacePort producer events: connections open windows, frames reach providers.
    fn drain_frame_ring_events(&mut self) -> bool {
        let events = match self.frame_ring.as_ref() {
            Some(ring) => ring.drain_events(),
            None => return false,
        };
        if events.is_empty() {
            return false;
        }
        for ev in events {
            let Some(route) = self.frame_ring.as_mut().map(|r| r.route(ev)) else {
                break;
            };
            match route {
                RingRoute::New { port, meta } => {
                    let sid = self.alloc_surface_id();
                    let tex_id = self.alloc_texture_id();
                    let provider = ExternalRingProvider::new(sid, port, tex_id, meta);
                    if self
                        .register_provider_window(
                            HostProvider::ExternalRing(Box::new(provider)),
                            None,
                        )
                        .is_some()
                    {
                        if let Some(ring) = self.frame_ring.as_mut() {
                            ring.bind_surface(port, sid);
                        }
                    } else if let Some(ring) = self.frame_ring.as_ref() {
                        ring.send(port, glyph_port::SurfacePortResponse::CloseRequested);
                        ring.disconnect(port);
                    }
                }
                RingRoute::Surface(sid, ev) => {
                    if let Some(HostProvider::ExternalRing(r)) = self.providers.get_mut(&sid) {
                        r.handle_ring_event(ev);
                    }
                }
                RingRoute::Closed(sid) => {
                    if let Some(HostProvider::ExternalRing(r)) = self.providers.get_mut(&sid) {
                        r.mark_closed();
                    }
                }
                RingRoute::Ignore => {}
            }
        }
        true
    }

    fn flush_provider_outboxes(&mut self) {
        let ring = self.frame_ring.as_ref();
        for provider in self.providers.values_mut() {
            provider.flush_outbox(&self.wayland, ring);
        }
    }

    fn forget_port_surface(&mut self, sid: SurfaceId) {
        self.wayland.forget(sid);
        if let Some(ring) = self.frame_ring.as_mut() {
            ring.forget(sid);
        }
    }

    fn collect_retired_buffers(&mut self) {
        for provider in self.providers.values_mut() {
            self.pending_gpu_releases
                .extend(provider.take_retired_buffers());
        }
    }

    /// Attach all retired DMA-BUF buffers to `gpu.queue.on_submitted_work_done` so clients never
    /// receive `BufferDone` while a previously submitted GPU render pass is still sampling them.
    fn schedule_pending_gpu_releases(&mut self) {
        if self.pending_gpu_releases.is_empty() {
            return;
        }
        let batch = std::mem::take(&mut self.pending_gpu_releases);
        if let Some(gpu) = self.gpu.as_ref() {
            let completed = Arc::clone(&self.completed_gpu_releases);
            let in_flight = Arc::clone(&self.in_flight_gpu_callbacks);
            let wake = self.make_wake_fn();
            in_flight.fetch_add(1, Ordering::AcqRel);
            gpu.queue.on_submitted_work_done(move || {
                if let Ok(mut q) = completed.lock() {
                    q.extend(batch);
                }
                in_flight.fetch_sub(1, Ordering::AcqRel);
                wake();
            });
        } else {
            for (surface, buffer_id, commit_id) in batch {
                self.wayland
                    .send(glyph_wayland::WaylandCommand::BufferDone {
                        surface,
                        buffer_id,
                        commit_id,
                    });
            }
        }
    }

    /// Poll completed GPU submissions and emit deferred `WaylandCommand::BufferDone` releases.
    fn flush_completed_gpu_releases(&mut self) -> bool {
        if self.in_flight_gpu_callbacks.load(Ordering::Acquire) > 0 {
            if let Some(gpu) = self.gpu.as_ref() {
                let _ = gpu.device.poll(wgpu::PollType::Poll);
            }
        }
        let ready = match self.completed_gpu_releases.lock() {
            Ok(mut q) if !q.is_empty() => std::mem::take(&mut *q),
            _ => return false,
        };
        for (surface, buffer_id, commit_id) in ready {
            self.wayland
                .send(glyph_wayland::WaylandCommand::BufferDone {
                    surface,
                    buffer_id,
                    commit_id,
                });
        }
        true
    }

    fn active_popup_hit_regions(&self, output_id: OutputId) -> Vec<PopupHitRegion> {
        let Some(out) = self.wm.outputs.get(&output_id) else {
            return Vec::new();
        };
        let ws_ids: Vec<WorkspaceId> =
            if out.overview || self.wm.projection == CameraProjection::Perspective {
                out.workspaces.clone()
            } else {
                vec![out.active_workspace]
            };
        let mut out_regions = Vec::new();
        for ws_id in ws_ids {
            let Some(ws) = self.wm.workspaces.get(&ws_id) else {
                continue;
            };
            for win_id in ws
                .layout
                .windows()
                .into_iter()
                .chain(ws.floating.iter().copied())
            {
                let Some(win) = self.wm.windows.get(&win_id) else {
                    continue;
                };
                if !win.visible {
                    continue;
                }
                if let Some(HostProvider::Wayland(w)) = self.providers.get(&win.surface) {
                    for content_rect in w.popup_overlay_rects() {
                        out_regions.push(PopupHitRegion {
                            window: win.id,
                            surface: win.surface,
                            content_rect,
                        });
                    }
                }
            }
        }
        out_regions
    }

    fn dismiss_grabbing_popups_except(&mut self, keep: Option<SurfaceId>) {
        let mut dismissed_any = false;
        for (&sid, provider) in &mut self.providers {
            if keep == Some(sid) {
                continue;
            }
            if let HostProvider::Wayland(w) = provider {
                dismissed_any |= w.dismiss_grab_popups();
            }
        }
        if dismissed_any {
            self.flush_provider_outboxes();
        }
    }

    fn upload_provider_pixels(&mut self) -> bool {
        let (Some(gpu), Some(compositor)) = (self.gpu.as_ref(), self.compositor.as_mut()) else {
            return false;
        };
        let mut next_tex = self.next_texture_id;
        let mut uploaded = false;
        let mut gpu_errors = Vec::new();
        for provider in self.providers.values_mut() {
            uploaded |= provider.upload_pixels_with_errors(gpu, compositor, &mut gpu_errors);
            uploaded |= provider.sync_child_surfaces_with_errors(
                gpu,
                compositor,
                &mut || {
                    let id = next_tex;
                    next_tex += 1;
                    id
                },
                &mut gpu_errors,
            );
        }
        for err in gpu_errors {
            self.diagnostics.record("warn", "dmabuf", err);
        }
        self.next_texture_id = next_tex;
        self.collect_retired_buffers();
        self.schedule_pending_gpu_releases();
        uploaded
    }

    /// Act on a palette outcome; returns `true` when the event was the palette's.
    fn apply_palette_outcome(
        &mut self,
        event_loop: &ActiveEventLoop,
        output_id: OutputId,
        outcome: PaletteOutcome,
    ) {
        match outcome {
            PaletteOutcome::Execute(cmd) => {
                self.dismiss_transient_notice_on_user_action();
                self.dispatch_host_key_command(event_loop, output_id, cmd);
            }
            PaletteOutcome::Closed => {
                self.dismiss_transient_notice_on_user_action();
                self.screens.mark_redraw_all();
            }
            PaletteOutcome::Updated => {
                self.screens.mark_redraw_all();
            }
            PaletteOutcome::Ignored => {}
        }
    }

    fn apply_settings_outcome(&mut self, outcome: SettingsOutcome) {
        match outcome {
            SettingsOutcome::Ignored => {}
            SettingsOutcome::Redraw | SettingsOutcome::Closed => {
                self.screens.mark_redraw_all();
            }
            SettingsOutcome::ApplyConfig {
                next,
                persist,
                clear_cli_wm_mod,
            } => {
                let res = self.apply_live_config_inner(*next, persist, clear_cli_wm_mod);
                if persist {
                    self.settings
                        .on_save_result(res, self.config_path.as_deref());
                } else if let Err(err) = res {
                    log::warn!("glyph-host: live settings apply failed: {err}");
                    self.settings
                        .on_save_result(Err(err), self.config_path.as_deref());
                }
                self.screens.mark_redraw_all();
            }
        }
    }

    fn add_output_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        logical_size: (u32, u32),
    ) -> Result<OutputId, String> {
        let out_idx = self.next_output_index;
        self.next_output_index += 1;
        let out_name = format!("output-{out_idx}");
        let title = format!("glyph-host stage — {out_name}");

        let (out_id, _ws_id) = self.wm.add_output(
            out_name,
            (logical_size.0 as f32, logical_size.1 as f32),
            1.0,
        );

        let mut initial_cam =
            default_camera_for_viewport((logical_size.0 as f32, logical_size.1 as f32));
        initial_cam.projection = self.wm.projection;

        let gpu_ref = self.gpu.as_ref().ok_or("GPU context not initialized")?;
        let (_win_id, actual_logical, scale_factor, _format) = match self.screens.open_output(
            event_loop,
            gpu_ref,
            out_id,
            &title,
            logical_size,
            initial_cam,
        ) {
            Ok(opened) => opened,
            Err(err) => {
                self.wm.dispatch(WmAction::RemoveOutput(out_id));
                self.drain_wm_effects();
                return Err(err);
            }
        };

        if let Some(screen) = self.screens.get_mut(out_id) {
            let mut cam = default_camera_for_viewport(actual_logical);
            cam.projection = self.wm.projection;
            screen.camera = cam;
            screen.target_camera = cam;
        }

        self.wm.dispatch(WmAction::ResizeOutput {
            output: out_id,
            logical_size: actual_logical,
            scale_factor,
        });
        self.install_output_hud_layers(out_id);
        self.sync_output_camera_target(out_id);
        if let Some(screen) = self.screens.get_mut(out_id) {
            screen.snap_camera();
        }
        Ok(out_id)
    }

    fn install_output_hud_layers(&mut self, output_id: OutputId) {
        let dock_surface = self.alloc_surface_id();
        let minimap_surface = self.alloc_surface_id();
        let viewport_w = self
            .wm
            .outputs
            .get(&output_id)
            .map_or(1600.0, |o| o.logical_size.0);
        let (dock_anchor, dock_size, dock_excl) = dock_layer_layout(self.dock.config(), viewport_w);

        let before = self.wm.layers.len();
        self.wm.dispatch(WmAction::AddLayerSurface {
            output: output_id,
            surface: dock_surface,
            layer: LayerZ::Top,
            anchor: dock_anchor,
            size: dock_size,
            margin: [0.0; 4],
            exclusive_zone: dock_excl,
            keyboard: KeyboardInteractivity::None,
        });
        self.wm.dispatch(WmAction::AddLayerSurface {
            output: output_id,
            surface: minimap_surface,
            layer: LayerZ::Overlay,
            anchor: LayerAnchor {
                top: false,
                bottom: true,
                left: false,
                right: true,
            },
            size: (240.0, 128.0),
            margin: [0.0, 12.0, 12.0, 0.0],
            exclusive_zone: 0.0,
            keyboard: KeyboardInteractivity::None,
        });

        // Locate layer IDs created by `WmState::dispatch`, or register directly on Stage 0 where
        // `WmAction::AddLayerSurface` is still a stub.
        let mut dock_id = self
            .wm
            .layers
            .values()
            .find(|l| l.output == output_id && l.surface == dock_surface)
            .map(|l| l.id);
        let mut minimap_id = self
            .wm
            .layers
            .values()
            .find(|l| l.output == output_id && l.surface == minimap_surface)
            .map(|l| l.id);

        if self.wm.layers.len() == before || dock_id.is_none() || minimap_id.is_none() {
            let d_id = dock_id.unwrap_or_else(|| self.alloc_layer_id());
            let map_id = minimap_id.unwrap_or_else(|| self.alloc_layer_id());
            self.wm.layers.insert(
                d_id,
                LayerSurface {
                    id: d_id,
                    surface: dock_surface,
                    output: output_id,
                    layer: LayerZ::Top,
                    anchor: dock_anchor,
                    size: dock_size,
                    margin: [0.0; 4],
                    exclusive_zone: dock_excl,
                    keyboard: KeyboardInteractivity::None,
                    visible: true,
                },
            );
            self.wm.layers.insert(
                map_id,
                LayerSurface {
                    id: map_id,
                    surface: minimap_surface,
                    output: output_id,
                    layer: LayerZ::Overlay,
                    anchor: LayerAnchor {
                        top: false,
                        bottom: true,
                        left: false,
                        right: true,
                    },
                    size: (240.0, 128.0),
                    margin: [0.0, 12.0, 12.0, 0.0],
                    exclusive_zone: 0.0,
                    keyboard: KeyboardInteractivity::None,
                    visible: self.dock.config().minimap_visible,
                },
            );
            self.wm.relayout_all();
            dock_id = Some(d_id);
            minimap_id = Some(map_id);
        }

        let ids = OutputHudIds {
            dock: dock_id.expect("dock layer id"),
            minimap: minimap_id.expect("minimap layer id"),
        };
        sync_output_dock_and_minimap_layers(
            &mut self.wm,
            ids.dock,
            ids.minimap,
            self.dock.config(),
        );
        self.output_huds.insert(output_id, ids);
    }

    fn sync_dock_layers_all(&mut self) {
        let cfg = self.dock.config().clone();
        self.live_config.dock = cfg.clone();
        let hud_ids: Vec<OutputHudIds> = self.output_huds.values().copied().collect();
        for ids in hud_ids {
            sync_output_dock_and_minimap_layers(&mut self.wm, ids.dock, ids.minimap, &cfg);
        }
    }

    fn dock_hit_region_for(&self, output_id: OutputId) -> Option<(Rect2D, UiDrawList)> {
        let ids = self.output_huds.get(&output_id)?;
        let regions = self.hud_hit_regions.get(&output_id)?;
        regions
            .iter()
            .find(|r| r.layer_id == ids.dock)
            .map(|r| (r.rect, r.draw_list.clone()))
    }

    fn apply_dock_actions(
        &mut self,
        event_loop: &ActiveEventLoop,
        output_id: OutputId,
        actions: Vec<DockAction>,
        config_mutated: bool,
    ) {
        if config_mutated {
            self.sync_dock_layers_all();
            self.mark_state_dirty();
        }
        for action in actions {
            if !matches!(action, DockAction::KillHidden(_))
                && matches!(
                    self.kill_arm.armed_target(Instant::now()),
                    Some(ArmedKillTarget::HiddenTerminal(_))
                )
            {
                let _ = self.kill_arm.cancel();
            }
            tracing::info!(
                target: "glyph_host::dock",
                output_id = output_id.0,
                action = ?action,
                "dock action"
            );
            match action {
                DockAction::Wm(wm_action) => {
                    self.dispatch_wm_action(wm_action);
                }
                DockAction::FocusSurface(win_id) => {
                    self.dispatch_wm_action(WmAction::FocusWindow(win_id));
                    if self.wm.is_floating_window(win_id) {
                        self.dispatch_wm_action(WmAction::RaiseFloating(win_id));
                    }
                }
                DockAction::CloseSurface(win_id) => {
                    self.dispatch_wm_action(WmAction::CloseWindow(win_id));
                }
                DockAction::AttachHidden(termd_id) => {
                    self.attach_hidden_terminal(&termd_id);
                }
                DockAction::KillHidden(termd_id) => {
                    self.trigger_kill_hidden_terminal(&termd_id);
                }
                DockAction::ToggleCollapse
                | DockAction::FlipSide
                | DockAction::SetSide(_)
                | DockAction::SetWidth(_)
                | DockAction::ToggleMinimap => {}
                DockAction::ToggleFitAllOverview => {
                    self.dispatch_wm_action(WmAction::ToggleFitAllOverview);
                }
                DockAction::ToggleSettings => {
                    self.dispatch_host_key_command(
                        event_loop,
                        output_id,
                        HostKeyCommand::ToggleSettings,
                    );
                }
                DockAction::SpawnTerminal => {
                    self.dispatch_host_key_command(
                        event_loop,
                        output_id,
                        HostKeyCommand::SpawnTerminal,
                    );
                }
                DockAction::SpawnRepoScene => {
                    self.dispatch_host_key_command(
                        event_loop,
                        output_id,
                        HostKeyCommand::SpawnRepoScene,
                    );
                }
                DockAction::TogglePalette => {
                    self.dispatch_host_key_command(
                        event_loop,
                        output_id,
                        HostKeyCommand::TogglePalette,
                    );
                }
            }
        }
    }

    fn register_provider_window(
        &mut self,
        provider: HostProvider,
        workspace: Option<WorkspaceId>,
    ) -> Option<(WindowId, SurfaceId)> {
        self.register_provider_window_split(provider, workspace, SplitPlacement::Default)
    }

    fn register_provider_window_split(
        &mut self,
        provider: HostProvider,
        workspace: Option<WorkspaceId>,
        split: SplitPlacement,
    ) -> Option<(WindowId, SurfaceId)> {
        let meta = provider.as_provider().meta().clone();
        let sid = provider.as_provider().surface_id();
        let spec = WindowSpec {
            surface: sid,
            title: meta.title.clone(),
            app_id: meta.app_id,
            constraints: meta.constraints,
            initial_depth: meta.initial_depth,
            takes_key_focus: meta.takes_key_focus,
            workspace,
        };
        let win_id = self.wm.open_window_split(spec, split)?;
        self.providers.insert(sid, provider);
        self.mark_state_dirty();
        if let Some(ctrl) = &self.control_server {
            ctrl.broadcast_event(&WmEvent::WindowOpened {
                window: win_id,
                title: meta.title,
            });
        }
        Some((win_id, sid))
    }

    fn focused_terminal_cwd(&self) -> Option<String> {
        let win_id = self.wm.seat.keyboard_focus?;
        let win = self.wm.windows.get(&win_id)?;
        match self.providers.get(&win.surface)? {
            HostProvider::Terminal(term) => {
                let live_pwd = term.pwd();
                let cached_cwd = term.termd_id().and_then(|id| {
                    self.cached_termd_list
                        .iter()
                        .find(|info| info.id == id)
                        .map(|info| info.cwd.as_str())
                });
                resolve_split_cwd_from_candidates(live_pwd, cached_cwd, None)
            }
            HostProvider::Scene3D(scene) => {
                resolve_split_cwd_from_candidates(None, None, Some(scene.repo_dir()))
            }
            HostProvider::Wayland(_)
            | HostProvider::ExternalRing(_)
            | HostProvider::RemoteStream(_) => None,
        }
    }

    fn spawn_terminal(
        &mut self,
        title: Option<String>,
        command: Option<Vec<String>>,
    ) -> Result<(WindowId, SurfaceId), String> {
        self.spawn_terminal_with_placement(title, command, None, SplitPlacement::Default)
    }

    fn spawn_terminal_with_placement(
        &mut self,
        title: Option<String>,
        command: Option<Vec<String>>,
        cwd: Option<String>,
        split: SplitPlacement,
    ) -> Result<(WindowId, SurfaceId), String> {
        let mut next_sid = self.next_surface_id;
        let provider = {
            let hub = self
                .terminal_hub
                .as_mut()
                .ok_or_else(|| "terminal hub not initialized".to_owned())?;
            hub.spawn_terminal_with_cwd(
                &mut || {
                    let id = SurfaceId(next_sid);
                    next_sid += 1;
                    id
                },
                title.clone(),
                command.clone(),
                cwd.clone(),
            )
        };
        let provider = match provider {
            Ok(p) => p,
            Err(err) => {
                tracing::error!(
                    target: "glyph_host::terminal",
                    error = %err,
                    "spawn terminal failed"
                );
                self.record_diagnostic_error(
                    "terminal",
                    "TERM ERR",
                    format!("spawn terminal failed: {err}"),
                );
                return Err(err);
            }
        };
        self.next_surface_id = next_sid;
        match self.register_provider_window_split(
            HostProvider::Terminal(Box::new(provider)),
            None,
            split,
        ) {
            Some((win_id, sid)) => {
                tracing::info!(
                    target: "glyph_host::terminal",
                    window_id = win_id.0,
                    surface_id = sid.0,
                    ?split,
                    cwd = ?cwd,
                    "spawned terminal window"
                );
                self.diagnostics.record(
                    "info",
                    "terminal",
                    format!("spawned terminal window {} (surface {})", win_id.0, sid.0),
                );
                self.dismiss_transient_notice_on_user_action();
                self.refresh_hidden_terminals();
                Ok((win_id, sid))
            }
            None => {
                let err = "no active workspace available to host terminal window".to_owned();
                tracing::error!(target: "glyph_host::terminal", error = %err, "spawn terminal failed");
                self.record_diagnostic_error("terminal", "TERM ERR", &err);
                Err(err)
            }
        }
    }

    fn spawn_repo_scene(
        &mut self,
        dir: PathBuf,
        title: Option<String>,
    ) -> Result<(WindowId, SurfaceId), String> {
        let started = Instant::now();
        tracing::info!(
            target: "glyph_host::repo",
            dir = %dir.display(),
            "opening 3D repo scene"
        );
        let sid = self.alloc_surface_id();
        let tex_id = self.alloc_texture_id();
        let scale_factor = self
            .wm
            .seat
            .active_output
            .and_then(|o| self.screens.get(o))
            .map_or(1.0, |s| s.scale_factor);
        let opened = (|| {
            let gpu = self
                .gpu
                .as_ref()
                .ok_or_else(|| "GPU context not initialized".to_owned())?;
            let compositor = self
                .compositor
                .as_mut()
                .ok_or_else(|| "StageCompositor not initialized".to_owned())?;
            Scene3DProvider::open_repo(gpu, compositor, sid, tex_id, &dir, title, (800, 600))
        })();
        let mut provider = match opened {
            Ok(p) => p,
            Err(err) => {
                tracing::error!(
                    target: "glyph_host::repo",
                    dir = %dir.display(),
                    error = %err,
                    "failed opening 3D repo scene"
                );
                let label = repo_error_notice_label(&err);
                self.record_diagnostic_error(
                    "repo",
                    label,
                    format!("open 3D repo '{}': {err}", dir.display()),
                );
                return Err(err);
            }
        };
        provider.set_scale_factor(scale_factor);
        if let Some((win_id, sid)) =
            self.register_provider_window(HostProvider::Scene3D(Box::new(provider)), None)
        {
            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            tracing::info!(
                target: "glyph_host::repo",
                dir = %dir.display(),
                window_id = win_id.0,
                surface_id = sid.0,
                elapsed_ms,
                "opened 3D repo scene"
            );
            self.diagnostics.record(
                "info",
                "repo",
                format!(
                    "opened 3D repo '{}' in {:.0} ms (window {})",
                    dir.display(),
                    elapsed_ms,
                    win_id.0
                ),
            );
            self.dismiss_transient_notice_on_user_action();
            Ok((win_id, sid))
        } else {
            if let Some(comp) = self.compositor.as_mut() {
                comp.unregister_texture(tex_id);
            }
            let err = "no active workspace available to host 3D Repo window".to_owned();
            tracing::error!(
                target: "glyph_host::repo",
                dir = %dir.display(),
                error = %err,
                "failed registering 3D repo window"
            );
            self.record_diagnostic_error("repo", "REPO ERR", &err);
            Err(err)
        }
    }

    fn open_palette_with_prefix(&mut self, output_id: OutputId, prefix: Option<&str>) {
        let _ = self.kill_arm.cancel();
        if self.drag.is_active() {
            self.drag.cancel();
            self.set_output_cursor(output_id, CursorIcon::Default);
        }
        if self.dock.clear_interaction() {
            self.set_output_cursor(output_id, CursorIcon::Default);
        }
        self.settings.on_blur();
        self.hydrate_palette();
        match prefix {
            Some(p) => self.palette.open_prefilled(p),
            None => self.palette.open(),
        }
    }

    fn dismiss_transient_notice_on_user_action(&mut self) {
        if self.diagnostics.clear_notice() {
            self.screens.mark_redraw_all();
        }
    }

    /// Record a diagnostic error event, display a transient HUD notice pill, and request a redraw
    /// so errors arriving from idle `ControlCommand`s or background provider exits appear immediately.
    pub(crate) fn record_diagnostic_error(
        &mut self,
        category: &str,
        notice_label: impl Into<String>,
        message: impl Into<String>,
    ) {
        self.diagnostics
            .record_action_error(category, notice_label, message);
        self.screens.mark_redraw_all();
    }

    /// Record a diagnostic event with a custom transient HUD notice pill and request a redraw.
    pub(crate) fn record_diagnostic_notice(
        &mut self,
        level: &str,
        category: &str,
        notice_label: impl Into<String>,
        message: impl Into<String>,
        color: [f32; 4],
    ) {
        self.diagnostics
            .record_action_notice(level, category, notice_label, message, color);
        self.screens.mark_redraw_all();
    }

    /// Event-driven refresh of live terminals from `g3d-termd` (zero polling timers).
    /// Returns `true` when the cached list's visible metadata changed.
    fn refresh_hidden_terminals(&mut self) -> bool {
        let Some(hub) = self.terminal_hub.as_ref() else {
            return false;
        };
        if !hub.is_connected() {
            return false;
        }
        let next = hub.list_terminals();
        let changed = next.len() != self.cached_termd_list.len()
            || next
                .iter()
                .zip(&self.cached_termd_list)
                .any(|(a, b)| a.id != b.id || a.title != b.title || a.cwd != b.cwd);
        self.cached_termd_list = next;
        if let Some(ArmedKillTarget::HiddenTerminal(armed_id)) =
            self.kill_arm.armed_target(Instant::now()).cloned()
        {
            if !self.cached_termd_list.iter().any(|t| t.id == armed_id) {
                let _ = self.kill_arm.cancel();
            }
        }
        changed
    }

    fn open_local_termd_ids(&self) -> HashSet<String> {
        self.providers
            .values()
            .filter_map(|p| match p {
                HostProvider::Terminal(t) => t.termd_id().map(str::to_owned),
                _ => None,
            })
            .collect()
    }

    fn build_hidden_terminal_entries(&self, now: Instant) -> Vec<DockHiddenTerminalEntry> {
        let open_ids = self.open_local_termd_ids();
        let home = std::env::var("HOME").ok();
        collect_hidden_terminal_entries(
            &self.cached_termd_list,
            &open_ids,
            &self.fleet,
            &self.kill_arm,
            now,
            home.as_deref(),
        )
    }

    fn attach_hidden_terminal(&mut self, termd_id: &str) {
        let _ = self.kill_arm.cancel();
        // If already open on Stage, simply focus/raise the existing window.
        let existing_win = self.providers.iter().find_map(|(&sid, p)| match p {
            HostProvider::Terminal(t) if t.termd_id() == Some(termd_id) => {
                self.wm.surface_window.get(&sid).copied()
            }
            _ => None,
        });
        if let Some(win_id) = existing_win {
            self.dispatch_wm_action(WmAction::FocusWindow(win_id));
            if self.wm.is_floating_window(win_id) {
                self.dispatch_wm_action(WmAction::RaiseFloating(win_id));
            }
            self.screens.mark_redraw_all();
            return;
        }

        let mut next_sid = self.next_surface_id;
        let attached = {
            let Some(hub) = self.terminal_hub.as_mut() else {
                self.record_diagnostic_error(
                    "terminal",
                    "ATTACH ERR",
                    format!("cannot attach hidden terminal '{termd_id}': terminal hub offline"),
                );
                return;
            };
            hub.attach_existing(termd_id, &mut || {
                let id = SurfaceId(next_sid);
                next_sid += 1;
                id
            })
        };
        match attached {
            Ok(provider) => {
                self.next_surface_id = next_sid;
                if let Some((win_id, sid)) =
                    self.register_provider_window(HostProvider::Terminal(Box::new(provider)), None)
                {
                    tracing::info!(
                        target: "glyph_host::terminal",
                        termd_id = %termd_id,
                        window_id = win_id.0,
                        surface_id = sid.0,
                        "re-attached hidden terminal"
                    );
                    self.diagnostics.record(
                        "info",
                        "terminal",
                        format!(
                            "re-attached hidden terminal '{termd_id}' as window {}",
                            win_id.0
                        ),
                    );
                    self.refresh_hidden_terminals();
                    self.dismiss_transient_notice_on_user_action();
                    self.screens.mark_redraw_all();
                } else {
                    self.record_diagnostic_error(
                        "terminal",
                        "ATTACH ERR",
                        format!(
                            "no active workspace available to attach hidden terminal '{termd_id}'"
                        ),
                    );
                }
            }
            Err(err) => {
                tracing::warn!(
                    target: "glyph_host::terminal",
                    termd_id = %termd_id,
                    error = %err,
                    "failed re-attaching hidden terminal"
                );
                self.refresh_hidden_terminals();
                self.record_diagnostic_error(
                    "terminal",
                    "ATTACH ERR",
                    format!("attach hidden terminal '{termd_id}': {err}"),
                );
            }
        }
    }

    fn trigger_kill_hidden_terminal(&mut self, termd_id: &str) {
        let now = Instant::now();
        match self
            .kill_arm
            .trigger(ArmedKillTarget::HiddenTerminal(termd_id.to_owned()), now)
        {
            KillArmOutcome::Armed(_) => {
                tracing::info!(
                    target: "glyph_host::terminal",
                    termd_id = %termd_id,
                    "armed permanent kill for hidden terminal (click again within 3s)"
                );
                self.screens.mark_redraw_all();
            }
            KillArmOutcome::Confirmed(_) => {
                let res = match self.terminal_hub.as_ref() {
                    Some(hub) => hub.kill_terminal(termd_id),
                    None => Err("terminal hub not initialized".to_owned()),
                };
                match res {
                    Ok(()) => {
                        self.cached_termd_list.retain(|t| t.id != termd_id);
                        tracing::info!(
                            target: "glyph_host::terminal",
                            termd_id = %termd_id,
                            "permanently killed hidden terminal in g3d-termd"
                        );
                        self.diagnostics.record(
                            "info",
                            "terminal",
                            format!("permanently killed hidden terminal '{termd_id}'"),
                        );
                        self.screens.mark_redraw_all();
                    }
                    Err(err) => {
                        tracing::warn!(
                            target: "glyph_host::terminal",
                            termd_id = %termd_id,
                            error = %err,
                            "permanent kill of hidden terminal failed"
                        );
                        self.record_diagnostic_error(
                            "terminal",
                            "KILL ERR",
                            format!("kill hidden terminal '{termd_id}': {err}"),
                        );
                    }
                }
            }
        }
    }

    fn trigger_kill_focused_window(&mut self) {
        let Some(win_id) = self.wm.seat.keyboard_focus else {
            return;
        };
        let now = Instant::now();
        match self.kill_arm.trigger(ArmedKillTarget::Window(win_id), now) {
            KillArmOutcome::Armed(_) => {
                let shortcut = self.keybinds.display_for(KeybindAction::KillFocused);
                tracing::info!(
                    target: "glyph_host::action",
                    window_id = win_id.0,
                    shortcut = %shortcut,
                    "armed permanent kill for focused window (press again within 3s)"
                );
                self.screens.mark_redraw_all();
            }
            KillArmOutcome::Confirmed(_) => {
                self.permanently_kill_window(win_id);
            }
        }
    }

    fn permanently_kill_window(&mut self, win_id: WindowId) {
        let Some(sid) = self.wm.windows.get(&win_id).map(|w| w.surface) else {
            return;
        };
        enum KillTarget {
            LocalTerminal(String),
            WaylandClient(glyph_wayland::ClientId),
            SurfaceOnly(&'static str),
        }
        let target = match self.providers.get(&sid) {
            Some(HostProvider::Terminal(t)) => match t.termd_id() {
                Some(tid) => KillTarget::LocalTerminal(tid.to_owned()),
                None => KillTarget::SurfaceOnly("remote/offline terminal"),
            },
            Some(HostProvider::Wayland(w)) => KillTarget::WaylandClient(w.client_id()),
            Some(HostProvider::Scene3D(_)) => KillTarget::SurfaceOnly("3D repo scene"),
            Some(HostProvider::ExternalRing(_)) => KillTarget::SurfaceOnly("external frame ring"),
            Some(HostProvider::RemoteStream(_)) => KillTarget::SurfaceOnly("remote stream"),
            None => KillTarget::SurfaceOnly("window"),
        };

        match target {
            KillTarget::LocalTerminal(termd_id) => {
                let kill_res = match self.terminal_hub.as_ref() {
                    Some(hub) => hub.kill_terminal(&termd_id),
                    None => Err("terminal hub not initialized".to_owned()),
                };
                match kill_res {
                    Ok(()) => {
                        self.cached_termd_list.retain(|t| t.id != termd_id);
                        self.pending_kill_termd_ids.insert(termd_id.clone());
                        tracing::info!(
                            target: "glyph_host::terminal",
                            window_id = win_id.0,
                            termd_id = %termd_id,
                            "permanently killed focused terminal in g3d-termd"
                        );
                        self.diagnostics.record(
                            "info",
                            "terminal",
                            format!(
                                "permanently killed terminal '{termd_id}' (window {})",
                                win_id.0
                            ),
                        );
                        self.wm.dispatch(WmAction::CloseWindow(win_id));
                        self.mark_state_dirty();
                    }
                    Err(err) => {
                        tracing::warn!(
                            target: "glyph_host::terminal",
                            window_id = win_id.0,
                            termd_id = %termd_id,
                            error = %err,
                            "permanent kill of focused terminal failed"
                        );
                        self.record_diagnostic_error(
                            "terminal",
                            "KILL ERR",
                            format!("kill terminal '{termd_id}': {err}"),
                        );
                    }
                }
            }
            KillTarget::WaylandClient(client_id) => {
                let peer_pid = self.wayland.client_pid(client_id);
                let tracked_pid = peer_pid.and_then(|p| self.launcher.resolve_tracked_pid(p));
                if let Some(pid) = tracked_pid {
                    match self.launcher.kill_pid(pid) {
                        Ok(()) => {
                            tracing::info!(
                                target: "glyph_host::app",
                                window_id = win_id.0,
                                client = client_id.0,
                                peer_pid = ?peer_pid,
                                tracked_pid = pid,
                                "permanently killed tracked Wayland app"
                            );
                            self.diagnostics.record(
                                "info",
                                "app",
                                format!(
                                    "permanently killed tracked app pid {pid} (window {})",
                                    win_id.0
                                ),
                            );
                        }
                        Err(err) => {
                            tracing::warn!(
                                target: "glyph_host::app",
                                window_id = win_id.0,
                                tracked_pid = pid,
                                error = %err,
                                "failed signaling tracked Wayland app"
                            );
                            self.record_diagnostic_error(
                                "app",
                                "KILL ERR",
                                format!("kill tracked app pid {pid}: {err}"),
                            );
                        }
                    }
                } else {
                    tracing::info!(
                        target: "glyph_host::wayland",
                        window_id = win_id.0,
                        client = client_id.0,
                        peer_pid = ?peer_pid,
                        "force-closing untracked Wayland surface (not owned by AppLauncher)"
                    );
                    self.diagnostics.record(
                        "info",
                        "wayland",
                        format!(
                            "closed untracked Wayland window {} (client {})",
                            win_id.0, client_id.0
                        ),
                    );
                }
                // Force-close WM window directly (sends CloseToplevel + drops surface immediately).
                self.wm.dispatch(WmAction::CloseWindow(win_id));
                self.mark_state_dirty();
            }
            KillTarget::SurfaceOnly(kind) => {
                tracing::info!(
                    target: "glyph_host::action",
                    window_id = win_id.0,
                    kind,
                    "closed focused surface via permanent kill"
                );
                self.diagnostics.record(
                    "info",
                    "action",
                    format!("closed {kind} window {}", win_id.0),
                );
                self.wm.dispatch(WmAction::CloseWindow(win_id));
                self.mark_state_dirty();
            }
        }
        self.screens.mark_redraw_all();
    }

    /// Dispatch a `WmAction`, intercepting user close requests on live Wayland windows so
    /// clients that refuse close (e.g. a "Save changes?" prompt) remain visible and interactive
    /// until the client actually closes its toplevel.
    fn dispatch_wm_action(&mut self, action: WmAction) {
        let close_target = match action {
            WmAction::CloseFocused => self.wm.seat.keyboard_focus,
            WmAction::CloseWindow(w) => Some(w),
            _ => None,
        };
        if let Some(win_id) = close_target {
            if let Some(sid) = self.wm.windows.get(&win_id).map(|w| w.surface) {
                if let Some(HostProvider::Wayland(w)) = self.providers.get_mut(&sid) {
                    if !w.is_closed() {
                        w.request_graceful_close();
                        self.flush_provider_outboxes();
                        return;
                    }
                }
            }
        }
        self.wm.dispatch(action);
        self.mark_state_dirty();
    }

    fn dispatch_host_key_command(
        &mut self,
        event_loop: &ActiveEventLoop,
        output_id: OutputId,
        cmd: HostKeyCommand,
    ) {
        tracing::info!(
            target: "glyph_host::action",
            output_id = output_id.0,
            command = ?cmd,
            "dispatch host command"
        );
        match cmd {
            HostKeyCommand::Wm(action) => {
                self.dispatch_wm_action(action);
            }
            HostKeyCommand::KillFocused => {
                self.trigger_kill_focused_window();
            }
            HostKeyCommand::SpawnTerminal => {
                let _ = self.spawn_terminal(None, None);
            }
            HostKeyCommand::SplitTerminalVertical => {
                let cwd = self.focused_terminal_cwd();
                let _ =
                    self.spawn_terminal_with_placement(None, None, cwd, SplitPlacement::Vertical);
            }
            HostKeyCommand::SplitTerminalHorizontal => {
                let cwd = self.focused_terminal_cwd();
                let _ =
                    self.spawn_terminal_with_placement(None, None, cwd, SplitPlacement::Horizontal);
            }
            HostKeyCommand::SpawnRepoScene => {
                let cwd = std::env::current_dir().ok();
                let home = std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from);
                if let Some(dir) = resolve_default_repo_dir(
                    self.opts.repo_dir.as_deref(),
                    cwd.as_deref(),
                    home.as_deref(),
                ) {
                    let _ = self.spawn_repo_scene(dir, None);
                } else {
                    tracing::info!(
                        target: "glyph_host::repo",
                        cwd = ?cwd,
                        "no git repo root found below $HOME; opening palette with 'repo '"
                    );
                    self.record_diagnostic_notice(
                        "info",
                        "repo",
                        "NO REPO: type path",
                        "No git repository found from current directory — type a path after 'repo '",
                        NOTICE_ACTION_WARN_COLOR,
                    );
                    self.open_palette_with_prefix(output_id, Some("repo "));
                }
            }
            HostKeyCommand::SpawnRepoAt(dir) => {
                let _ = self.spawn_repo_scene(dir, None);
            }
            HostKeyCommand::AddOutputWindow => {
                let size = self.opts.window_size;
                if let Err(err) = self.add_output_window(event_loop, size) {
                    tracing::warn!(
                        target: "glyph_host::output",
                        error = %err,
                        "AddOutputWindow failed"
                    );
                    self.record_diagnostic_error(
                        "output",
                        "OUT ERR",
                        format!("AddOutputWindow failed: {err}"),
                    );
                }
            }
            HostKeyCommand::ResetCamera => {
                self.user_orbited_3d.remove(&output_id);
                if let Some(screen) = self.screens.get_mut(output_id) {
                    screen.reset_camera();
                }
                self.sync_output_camera_target(output_id);
                self.screens.mark_redraw(output_id);
            }
            HostKeyCommand::TogglePalette => {
                if self.palette.is_open() {
                    self.palette.close();
                } else {
                    self.open_palette_with_prefix(output_id, None);
                }
            }
            HostKeyCommand::SaveState => {
                self.save_state_explicit();
            }
            HostKeyCommand::LaunchApp(argv) => match self.launch_wayland_app(&argv) {
                Ok(info) => {
                    let msg = match &info.log_path {
                        Some(path) => format!(
                            "launched {} (pid {}, log={})",
                            info.name,
                            info.pid,
                            path.display()
                        ),
                        None => format!("launched {} (pid {})", info.name, info.pid),
                    };
                    self.diagnostics.record("info", "app", msg);
                    self.dismiss_transient_notice_on_user_action();
                }
                Err(err) => {
                    tracing::warn!(
                        target: "glyph_host::app",
                        ?argv,
                        error = %err,
                        "launching app failed"
                    );
                    self.record_diagnostic_error(
                        "app",
                        "APP ERR",
                        format!("launch {argv:?}: {err}"),
                    );
                }
            },
            HostKeyCommand::LaunchTerminalApp { title, argv } => {
                let _ = self.spawn_terminal(Some(title), Some(argv));
            }
            HostKeyCommand::RefreshAppCache => {
                let apps = self.launcher.refresh(true).to_vec();
                self.palette.set_launcher_apps(&apps);
                tracing::info!(
                    target: "glyph_host::launcher",
                    count = apps.len(),
                    "refreshed launcher cache"
                );
            }
            HostKeyCommand::KillApp(pid) => {
                if let Err(err) = self.launcher.kill_pid(pid) {
                    tracing::warn!(
                        target: "glyph_host::app",
                        pid,
                        error = %err,
                        "KillApp failed"
                    );
                    self.record_diagnostic_error(
                        "app",
                        "KILL ERR",
                        format!("KillApp({pid}): {err}"),
                    );
                }
            }
            HostKeyCommand::TogglePerfHud => {
                let mut next = self.debug_overlay;
                next.toggle_perf_hud();
                self.set_debug_overlay(next);
            }
            HostKeyCommand::ToggleDock => {
                self.dock.toggle_collapsed();
                self.sync_dock_layers_all();
                self.mark_state_dirty();
            }
            HostKeyCommand::ToggleMinimap => {
                self.dock.toggle_minimap();
                self.sync_dock_layers_all();
                self.mark_state_dirty();
            }
            HostKeyCommand::ToggleNavigationMode => {
                let mut next = self.live_config.clone();
                next.wm.navigation_mode = match next.wm.navigation_mode {
                    NavigationMode::CameraPan => NavigationMode::RowSlide,
                    NavigationMode::RowSlide => NavigationMode::CameraPan,
                };
                let label = match next.wm.navigation_mode {
                    NavigationMode::CameraPan => "Camera Pan",
                    NavigationMode::RowSlide => "Row Slide",
                };
                if let Err(err) = self.apply_live_config_inner(next, false, false) {
                    tracing::warn!(
                        target: "glyph_host::config",
                        error = %err,
                        "ToggleNavigationMode failed"
                    );
                } else {
                    self.diagnostics
                        .record("info", "wm", format!("navigation mode -> {label}"));
                }
            }
            HostKeyCommand::ToggleSettings => {
                if !self.settings.is_open() {
                    let _ = self.kill_arm.cancel();
                    if self.drag.is_active() {
                        self.drag.cancel();
                        self.set_output_cursor(output_id, CursorIcon::Default);
                    }
                    if self.dock.is_dragging() {
                        self.dock.clear_interaction();
                        self.set_output_cursor(output_id, CursorIcon::Default);
                    }
                    if self.palette.is_open() {
                        self.palette.close();
                    }
                }
                self.settings.toggle();
            }
        }
        self.drain_wm_effects();
        self.screens.mark_redraw_all();
    }

    /// Drain pending control requests, returning `(handled_any, mutated_any)`.
    fn drain_control_requests(&mut self) -> (bool, bool) {
        let pending = match self.control_server.as_ref() {
            Some(server) => server.drain_requests(),
            None => return (false, false),
        };
        if pending.is_empty() {
            return (false, false);
        }
        let mut mutated = false;
        for item in pending {
            if let ControlCommand::Dispatch { action } = &item.request.command {
                let close_target = match action {
                    WmAction::CloseFocused => self.wm.seat.keyboard_focus,
                    WmAction::CloseWindow(w) => Some(*w),
                    _ => None,
                };
                if let Some(win_id) = close_target {
                    if let Some(sid) = self.wm.windows.get(&win_id).map(|w| w.surface) {
                        if let Some(HostProvider::Wayland(w)) = self.providers.get_mut(&sid) {
                            if !w.is_closed() {
                                w.request_graceful_close();
                                self.flush_provider_outboxes();
                                mutated = true;
                                let req_id = item.request.id;
                                item.respond(ControlResponse::ok(
                                    req_id,
                                    serde_json::json!({ "close_requested": win_id.0 }),
                                ));
                                continue;
                            }
                        }
                    }
                }
            }
            if let Some(resp) = handle_wm_control(&mut self.wm, &item.request) {
                if matches!(item.request.command, ControlCommand::Dispatch { .. }) {
                    self.mark_state_dirty();
                    mutated = true;
                }
                item.respond(resp);
                continue;
            }
            let req_id = item.request.id;
            let is_mutating = !matches!(
                item.request.command,
                ControlCommand::ListPorts
                    | ControlCommand::Inspect
                    | ControlCommand::ListApps
                    | ControlCommand::QueryAdapter { .. }
                    | ControlCommand::SampleFrames { .. }
                    | ControlCommand::SurfaceTree
                    | ControlCommand::DumpScene { .. }
                    | ControlCommand::CaptureOutput { .. }
                    | ControlCommand::GetConfig
                    | ControlCommand::PluginStatus
                    | ControlCommand::ListTemplates
                    | ControlCommand::ListProbes
            );
            let resp = match item.request.command.clone() {
                ControlCommand::SpawnTerminal { title, command } => {
                    match self.spawn_terminal(title, command) {
                        Ok((win_id, sid)) => ControlResponse::ok(
                            req_id,
                            serde_json::json!({
                                "window_id": win_id.0,
                                "surface_id": sid.0,
                            }),
                        ),
                        Err(e) => ControlResponse::err(req_id, e),
                    }
                }
                ControlCommand::SpawnRepoScene { path, title } => {
                    let resolved = if path.trim().is_empty() {
                        let cwd = std::env::current_dir().ok();
                        let home = std::env::var_os("HOME")
                            .filter(|v| !v.is_empty())
                            .map(PathBuf::from);
                        resolve_default_repo_dir(
                            self.opts.repo_dir.as_deref(),
                            cwd.as_deref(),
                            home.as_deref(),
                        )
                    } else {
                        Some(expand_tilde_path(path.trim()))
                    };
                    match resolved {
                        Some(dir) => match self.spawn_repo_scene(dir, title) {
                            Ok((win_id, sid)) => ControlResponse::ok(
                                req_id,
                                serde_json::json!({
                                    "window_id": win_id.0,
                                    "surface_id": sid.0,
                                }),
                            ),
                            Err(e) => ControlResponse::err(req_id, e),
                        },
                        None => {
                            let err = "no --stage-repo configured and no git repository found below $HOME; pass an explicit path".to_owned();
                            tracing::warn!(target: "glyph_host::repo", error = %err, "SpawnRepoScene rejected");
                            self.record_diagnostic_error("repo", "NO REPO", &err);
                            ControlResponse::err(req_id, err)
                        }
                    }
                }
                ControlCommand::ListPorts => ControlResponse::ok(req_id, self.list_ports()),
                ControlCommand::SpawnApp { argv, title } => {
                    // Wayland clients name their own toplevels; `title` has no channel to them.
                    if let Some(t) = title {
                        log::debug!("glyph-host: SpawnApp title {t:?} not applied (client-owned)");
                    }
                    match self.launch_wayland_app(&argv) {
                        Ok(info) => {
                            let msg = match &info.log_path {
                                Some(path) => format!(
                                    "launched {} (pid {}, log={})",
                                    info.name,
                                    info.pid,
                                    path.display()
                                ),
                                None => format!("launched {} (pid {})", info.name, info.pid),
                            };
                            self.diagnostics.record("info", "app", msg);
                            self.dismiss_transient_notice_on_user_action();
                            ControlResponse::ok(
                                req_id,
                                serde_json::json!({
                                    "pid": info.pid,
                                    "wayland_display": self.wayland.display(),
                                    "log_path": info.log_path,
                                }),
                            )
                        }
                        Err(e) => {
                            tracing::warn!(
                                target: "glyph_host::app",
                                ?argv,
                                error = %e,
                                "ControlCommand::SpawnApp failed"
                            );
                            self.record_diagnostic_error(
                                "app",
                                "APP ERR",
                                format!("launch {argv:?}: {e}"),
                            );
                            ControlResponse::err(req_id, e)
                        }
                    }
                }
                ControlCommand::SpawnRemoteTty {
                    host,
                    command,
                    title,
                } => match self.spawn_remote_tty_window(&host, command, title) {
                    Ok((win_id, sid)) => ControlResponse::ok(
                        req_id,
                        serde_json::json!({
                            "window_id": win_id.0,
                            "surface_id": sid.0,
                        }),
                    ),
                    Err(e) => ControlResponse::err(req_id, e),
                },
                ControlCommand::ConnectRemoteStream { addr, title } => {
                    match self.connect_remote_stream(&addr, title) {
                        Ok((win_id, sid)) => ControlResponse::ok(
                            req_id,
                            serde_json::json!({
                                "window_id": win_id.0,
                                "surface_id": sid.0,
                            }),
                        ),
                        Err(e) => ControlResponse::err(req_id, e),
                    }
                }
                ControlCommand::Inspect => {
                    let _ = self.refresh_hidden_terminals();
                    if self.evaluate_probes() {
                        mutated = true;
                    }
                    let inputs = self.build_inspect_inputs();
                    let telemetry = self.build_inspect_telemetry();
                    match serde_json::to_value(
                        self.metrics.snapshot_with_telemetry(inputs, telemetry),
                    ) {
                        Ok(val) => ControlResponse::ok(req_id, val),
                        Err(e) => {
                            ControlResponse::err(req_id, format!("inspect serialize failed: {e}"))
                        }
                    }
                }
                ControlCommand::SampleFrames { reset, include_raw } => {
                    let payload = self.metrics.sample_frames(reset, include_raw);
                    match serde_json::to_value(payload) {
                        Ok(val) => ControlResponse::ok(req_id, val),
                        Err(e) => ControlResponse::err(
                            req_id,
                            format!("sample_frames serialize failed: {e}"),
                        ),
                    }
                }
                ControlCommand::SurfaceTree => {
                    let _ = self.refresh_hidden_terminals();
                    ControlResponse::ok(req_id, self.build_surface_tree())
                }
                ControlCommand::DumpScene { output_id } => {
                    let target = output_id
                        .or(self.wm.seat.active_output)
                        .or_else(|| self.screens.output_ids().first().copied());
                    let dump = target
                        .and_then(|o| self.last_scene_dumps.get(&o).cloned())
                        .or_else(|| {
                            self.compositor
                                .as_ref()
                                .and_then(StageCompositor::inspect_last_plan)
                        });
                    match dump {
                        Some(d) => match serde_json::to_value(d) {
                            Ok(val) => ControlResponse::ok(req_id, val),
                            Err(e) => ControlResponse::err(
                                req_id,
                                format!("dump_scene serialize failed: {e}"),
                            ),
                        },
                        None => ControlResponse::err(req_id, "no rendered scene available yet"),
                    }
                }
                ControlCommand::CaptureOutput { output_id, path } => {
                    match self.capture_output_png(output_id, &path) {
                        Ok(val) => ControlResponse::ok(req_id, val),
                        Err(e) => ControlResponse::err(req_id, e),
                    }
                }
                ControlCommand::SetDebugOverlay { flags } => {
                    self.set_debug_overlay(flags);
                    ControlResponse::ok(req_id, serde_json::json!({ "flags": self.debug_overlay }))
                }
                ControlCommand::ReloadShader { shader, source } => {
                    match self.reload_shader_source(shader, source) {
                        Ok(val) => ControlResponse::ok(req_id, val),
                        Err(e) => {
                            // Even on reload error, redraw so status bar / PerfHud notice updates.
                            mutated = true;
                            ControlResponse::err(req_id, e)
                        }
                    }
                }
                ControlCommand::GetConfig => ControlResponse::ok(
                    req_id,
                    serde_json::json!({
                        "gen": self.config_gen,
                        "config": self.live_config,
                        "error": self.config_error,
                    }),
                ),
                ControlCommand::PatchConfig { patch, persist } => {
                    match StageConfigPatch::from_json_value(patch).and_then(|p| {
                        let clear_cli_wm_mod = p
                            .keybinds
                            .as_ref()
                            .is_some_and(crate::keybinds::KeybindConfigPatch::overrides_wm_mod);
                        let next = p.apply_to(&self.live_config)?;
                        self.apply_live_config_inner(next, persist, clear_cli_wm_mod)
                    }) {
                        Ok(gen) => ControlResponse::ok(
                            req_id,
                            serde_json::json!({
                                "gen": gen,
                                "persisted": persist,
                                "config": self.live_config,
                            }),
                        ),
                        Err(e) => ControlResponse::err(req_id, e),
                    }
                }
                ControlCommand::ListApps => {
                    let payload = self.launcher.list_apps_payload();
                    match serde_json::to_value(payload) {
                        Ok(val) => ControlResponse::ok(req_id, val),
                        Err(e) => {
                            ControlResponse::err(req_id, format!("list_apps serialize failed: {e}"))
                        }
                    }
                }
                ControlCommand::KillApp { pid } => match self.launcher.kill_pid(pid) {
                    Ok(()) => ControlResponse::ok(req_id, serde_json::json!({ "killed": pid })),
                    Err(e) => ControlResponse::err(req_id, e),
                },
                ControlCommand::RefreshAppCache => {
                    let apps = self.launcher.refresh(true).to_vec();
                    let count = apps.len();
                    self.palette.set_launcher_apps(&apps);
                    ControlResponse::ok(
                        req_id,
                        serde_json::json!({
                            "refreshed": true,
                            "app_count": count,
                            "cache_path": self.launcher.cache_path(),
                        }),
                    )
                }
                ControlCommand::QueryAdapter { name } => {
                    match name.trim().to_ascii_lowercase().as_str() {
                        "fleet" => ControlResponse::ok(req_id, self.fleet.query_json()),
                        other => ControlResponse::err(req_id, format!("unknown adapter '{other}'")),
                    }
                }
                ControlCommand::PluginStatus => {
                    match serde_json::to_value(self.ui_plugins.status()) {
                        Ok(val) => ControlResponse::ok(req_id, val),
                        Err(e) => ControlResponse::err(
                            req_id,
                            format!("plugin_status serialize failed: {e}"),
                        ),
                    }
                }
                ControlCommand::ReloadPlugin { path } => {
                    match self.reload_ui_plugin(path.as_deref().map(Path::new)) {
                        Ok(outcome) => match serde_json::to_value(outcome) {
                            Ok(val) => ControlResponse::ok(req_id, val),
                            Err(e) => ControlResponse::err(
                                req_id,
                                format!("reload_plugin serialize failed: {e}"),
                            ),
                        },
                        Err(e) => ControlResponse::err(req_id, e),
                    }
                }
                ControlCommand::ResetPlugin => {
                    let gen = self.ui_plugins.reset_to_builtin();
                    // Stop auto-watching until the next explicit reload so editing an old file
                    // does not silently re-enable a plugin the user reset to built-in.
                    self.plugin_watcher = None;
                    if let Some(srv) = self.control_server.as_ref() {
                        srv.broadcast_event(&WmEvent::PluginReloaded {
                            gen,
                            ok: true,
                            name: None,
                            error: None,
                        });
                    }
                    ControlResponse::ok(
                        req_id,
                        serde_json::json!({
                            "gen": gen,
                            "using_builtin_fallback": true,
                        }),
                    )
                }
                ControlCommand::UpsertTemplate { template } => {
                    match serde_json::from_value::<UiTemplate>(template) {
                        Ok(tpl) => match tpl.validate() {
                            Ok(()) => {
                                let id = tpl.id.clone();
                                if !self.templates.contains_key(&id)
                                    && self.templates.len() >= MAX_LIVE_TEMPLATES
                                {
                                    ControlResponse::err(
                                        req_id,
                                        format!(
                                            "template limit reached ({MAX_LIVE_TEMPLATES}); remove one before adding '{id}'"
                                        ),
                                    )
                                } else {
                                    let layer_id = self
                                        .templates
                                        .get(&id)
                                        .map(|(lid, _)| *lid)
                                        .unwrap_or_else(|| self.alloc_layer_id());
                                    let inspect_json = self.build_inspect_json(true);
                                    let visible = tpl.is_visible(&inspect_json);
                                    self.templates.insert(id.clone(), (layer_id, tpl));
                                    if let Some(srv) = self.control_server.as_ref() {
                                        srv.broadcast_event(&WmEvent::TemplateUpdated {
                                            id: id.clone(),
                                            active: visible,
                                        });
                                    }
                                    ControlResponse::ok(
                                        req_id,
                                        serde_json::json!({
                                            "id": id,
                                            "visible": visible,
                                            "active": visible,
                                            "count": self.templates.len(),
                                        }),
                                    )
                                }
                            }
                            Err(e) => {
                                ControlResponse::err(req_id, format!("invalid template: {e}"))
                            }
                        },
                        Err(e) => {
                            ControlResponse::err(req_id, format!("invalid template JSON: {e}"))
                        }
                    }
                }
                ControlCommand::RemoveTemplate { id } => {
                    let removed = self.remove_template_by_id(&id);
                    if self.templates.is_empty() {
                        self.template_pointer_captured = false;
                    }
                    ControlResponse::ok(
                        req_id,
                        serde_json::json!({
                            "id": id,
                            "removed": removed,
                            "count": self.templates.len(),
                        }),
                    )
                }
                ControlCommand::ListTemplates => {
                    let inspect_json = if self.templates.is_empty() {
                        serde_json::Value::Null
                    } else {
                        self.build_inspect_json(true)
                    };
                    let items: Vec<serde_json::Value> = self
                        .templates
                        .values()
                        .map(|(_, tpl)| {
                            let visible = tpl.is_visible(&inspect_json);
                            serde_json::json!({
                                "id": tpl.id,
                                "title": tpl.title,
                                "anchor": tpl.anchor,
                                "visible": visible,
                                "active": visible,
                            })
                        })
                        .collect();
                    ControlResponse::ok(req_id, serde_json::json!({ "templates": items }))
                }
                ControlCommand::UpsertProbe { probe } => {
                    match serde_json::from_value::<ProbeRule>(probe) {
                        Ok(rule) => match rule.compile() {
                            Ok(compiled) => {
                                let id = compiled.rule().id.clone();
                                if !self.probes.contains_key(&id)
                                    && self.probes.len() >= MAX_LIVE_PROBES
                                {
                                    ControlResponse::err(
                                        req_id,
                                        format!(
                                            "probe limit reached ({MAX_LIVE_PROBES}); remove one before adding '{id}'"
                                        ),
                                    )
                                } else {
                                    let inspect_json = self.build_inspect_json(false);
                                    let eval = compiled.evaluate(&inspect_json, &self.theme);
                                    let prev = self.probes.get(&id);
                                    let was_active = prev.is_some_and(|p| p.active);
                                    let mut trigger_count = prev.map_or(0, |p| p.trigger_count);
                                    if eval.active && !was_active {
                                        trigger_count = trigger_count.saturating_add(1);
                                    }
                                    let severity = compiled.rule().severity;
                                    let active = eval.active;
                                    let label = eval.label.clone();
                                    let entry = RegisteredProbe {
                                        compiled,
                                        active,
                                        label: eval.label,
                                        color: eval.color,
                                        trigger_count,
                                        last_error: eval.error,
                                    };
                                    self.probes.insert(id.clone(), entry);
                                    if active != was_active {
                                        if let Some(srv) = self.control_server.as_ref() {
                                            srv.broadcast_event(&WmEvent::ProbeTriggered {
                                                id: id.clone(),
                                                active,
                                                label: label.clone(),
                                                severity: severity.as_str().to_owned(),
                                            });
                                        }
                                    }
                                    ControlResponse::ok(
                                        req_id,
                                        serde_json::json!({
                                            "id": id,
                                            "active": active,
                                            "label": label,
                                            "severity": severity,
                                            "trigger_count": trigger_count,
                                            "count": self.probes.len(),
                                        }),
                                    )
                                }
                            }
                            Err(e) => ControlResponse::err(req_id, format!("invalid probe: {e}")),
                        },
                        Err(e) => ControlResponse::err(req_id, format!("invalid probe JSON: {e}")),
                    }
                }
                ControlCommand::RemoveProbe { id } => {
                    let removed_entry = self.probes.remove(&id);
                    let removed = removed_entry.is_some();
                    if let Some(entry) = removed_entry {
                        if entry.active {
                            if let Some(srv) = self.control_server.as_ref() {
                                srv.broadcast_event(&WmEvent::ProbeTriggered {
                                    id: id.clone(),
                                    active: false,
                                    label: entry.label,
                                    severity: entry.compiled.rule().severity.as_str().to_owned(),
                                });
                            }
                        }
                    }
                    ControlResponse::ok(
                        req_id,
                        serde_json::json!({
                            "id": id,
                            "removed": removed,
                            "count": self.probes.len(),
                        }),
                    )
                }
                ControlCommand::ListProbes => {
                    if self.evaluate_probes() {
                        mutated = true;
                    }
                    let items: Vec<ProbeStatus> =
                        self.probes.values().map(RegisteredProbe::status).collect();
                    ControlResponse::ok(req_id, serde_json::json!({ "probes": items }))
                }
                ControlCommand::SetSettingsWindow { open, tab } => {
                    if open {
                        match tab {
                            Some(ref tab_name) => match SettingsTab::parse(tab_name) {
                                Some(parsed) => {
                                    self.palette.close();
                                    self.settings.open_tab(parsed);
                                    ControlResponse::ok(
                                        req_id,
                                        serde_json::json!({
                                            "open": true,
                                            "tab": parsed.id(),
                                        }),
                                    )
                                }
                                None => ControlResponse::err(
                                    req_id,
                                    format!(
                                        "unknown settings tab '{tab_name}' (expected keybindings, colors, geometry, or behavior)"
                                    ),
                                ),
                            },
                            None => {
                                self.palette.close();
                                self.settings.open();
                                ControlResponse::ok(
                                    req_id,
                                    serde_json::json!({
                                        "open": true,
                                        "tab": self.settings.active_tab().id(),
                                    }),
                                )
                            }
                        }
                    } else {
                        self.settings.close();
                        ControlResponse::ok(req_id, serde_json::json!({ "open": false }))
                    }
                }
                _ => ControlResponse::err(req_id, "unsupported control command"),
            };
            if is_mutating && resp.ok {
                mutated = true;
            }
            item.respond(resp);
        }
        if mutated {
            self.drain_wm_effects();
            self.screens.mark_redraw_all();
        }
        (true, mutated)
    }

    fn poll_providers(&mut self, dt_secs: f32) -> bool {
        let mut any_changed = false;
        let mut messages = Vec::new();
        for provider in self.providers.values_mut() {
            messages.extend(provider.as_provider_mut().poll(dt_secs));
        }

        let mut unregistered = Vec::new();
        for msg in messages {
            match msg {
                SurfaceMessage::Register { .. } => {
                    any_changed = true;
                }
                SurfaceMessage::Commit {
                    surface,
                    ack_configure,
                    committed_size,
                    ..
                } => {
                    if self
                        .wm
                        .commit_surface(surface, ack_configure, committed_size)
                    {
                        any_changed = true;
                    }
                }
                SurfaceMessage::UpdateMeta {
                    surface,
                    title,
                    urgent,
                    constraints,
                } => {
                    if let Some(&win_id) = self.wm.surface_window.get(&surface) {
                        if let Some(win) = self.wm.windows.get_mut(&win_id) {
                            if let Some(t) = title {
                                win.title = t;
                            }
                            if let Some(u) = urgent {
                                win.flags.urgent = u;
                            }
                            if let Some(c) = constraints {
                                win.constraints = c;
                            }
                            any_changed = true;
                        }
                    }
                }
                SurfaceMessage::RequestFocus { surface } => {
                    if let Some(&win_id) = self.wm.surface_window.get(&surface) {
                        self.wm.dispatch(WmAction::FocusWindow(win_id));
                        any_changed = true;
                    }
                }
                SurfaceMessage::Unregister { surface } => {
                    unregistered.push(surface);
                    any_changed = true;
                }
            }
        }

        let mut refresh_hidden = false;
        for sid in unregistered {
            self.forget_port_surface(sid);
            if let Some(mut provider) = self.providers.remove(&sid) {
                if let HostProvider::Terminal(ref t) = provider {
                    if let Some(tid) = t.termd_id() {
                        self.cached_termd_list.retain(|info| info.id != tid);
                        let _ = self.kill_arm.cancel_if_hidden(tid);
                        refresh_hidden = true;
                    }
                }
                provider.flush_outbox(&self.wayland, self.frame_ring.as_ref());
                self.pending_gpu_releases
                    .extend(provider.take_retired_buffers());
                if let Some(comp) = self.compositor.as_mut() {
                    provider.unregister_gpu(comp);
                }
            }
            if let Some(&win_id) = self.wm.surface_window.get(&sid) {
                let _ = self.kill_arm.cancel_if_window(win_id);
                self.wm.dispatch(WmAction::CloseWindow(win_id));
            }
        }
        if refresh_hidden {
            self.refresh_hidden_terminals();
        }
        self.schedule_pending_gpu_releases();

        any_changed
    }

    fn drain_wm_effects(&mut self) {
        let effects = self.wm.drain_effects();
        for effect in effects {
            match effect {
                WmEffect::ConfigureWindow {
                    surface,
                    mut configure,
                    ..
                } => {
                    if !configure.flags.fullscreen {
                        configure.height = (configure.height - self.theme.titlebar_height).max(1.0);
                    }
                    if let Some(provider) = self.providers.get_mut(&surface) {
                        provider
                            .as_provider_mut()
                            .handle_message(CompositorMessage::Configure { surface, configure });
                    }
                }
                WmEffect::CloseSurface { window, surface } => {
                    let _ = self.kill_arm.cancel_if_window(window);
                    self.pointer_router.clear_window(window);
                    self.drag.clear_window(window);
                    self.animator.forget(window);
                    self.window_titlebars.remove(&window);
                    self.mark_state_dirty();
                    self.forget_port_surface(surface);
                    let mut hid_local_termd_id: Option<String> = None;
                    if let Some(mut provider) = self.providers.remove(&surface) {
                        if let HostProvider::Terminal(ref t) = provider {
                            if let Some(tid) = t.termd_id() {
                                if !self.pending_kill_termd_ids.remove(tid) && !self.shutting_down {
                                    hid_local_termd_id = Some(tid.to_owned());
                                }
                            }
                        }
                        provider
                            .as_provider_mut()
                            .handle_message(CompositorMessage::CloseRequested { surface });
                        // Deliver the close (and anything queued before it) before dropping.
                        provider.flush_outbox(&self.wayland, self.frame_ring.as_ref());
                        self.pending_gpu_releases
                            .extend(provider.take_retired_buffers());
                        if let Some(comp) = self.compositor.as_mut() {
                            provider.unregister_gpu(comp);
                            comp.forget_window(window);
                        }
                        self.schedule_pending_gpu_releases();
                    } else if let Some(comp) = self.compositor.as_mut() {
                        comp.forget_window(window);
                    }
                    if let Some(tid) = hid_local_termd_id {
                        tracing::info!(
                            target: "glyph_host::terminal",
                            window_id = window.0,
                            termd_id = %tid,
                            "hid terminal (kept PTY running in g3d-termd)"
                        );
                        self.diagnostics.record(
                            "info",
                            "terminal",
                            format!("hid terminal '{tid}' (PTY kept alive in g3d-termd)"),
                        );
                        self.refresh_hidden_terminals();
                    }
                    if let Some(ctrl) = &self.control_server {
                        ctrl.broadcast_event(&WmEvent::WindowClosed { window });
                    }
                    self.screens.mark_redraw_all();
                }
                WmEffect::FocusChanged { previous, current } => {
                    let _ = self.kill_arm.cancel_if_focus_changed(current);
                    let ring = self.frame_ring.as_ref();
                    if let Some(prev_win) = previous {
                        if let Some(prev_sid) = self.wm.windows.get(&prev_win).map(|w| w.surface) {
                            if let Some(p) = self.providers.get_mut(&prev_sid) {
                                p.as_provider_mut()
                                    .handle_message(CompositorMessage::Focus {
                                        surface: prev_sid,
                                        focused: false,
                                    });
                                // Flush leave before enter so focus handoff is strictly ordered.
                                p.flush_outbox(&self.wayland, ring);
                            }
                        }
                    }
                    if let Some(cur_win) = current {
                        if let Some(cur_sid) = self.wm.windows.get(&cur_win).map(|w| w.surface) {
                            if let Some(p) = self.providers.get_mut(&cur_sid) {
                                p.as_provider_mut()
                                    .handle_message(CompositorMessage::Focus {
                                        surface: cur_sid,
                                        focused: true,
                                    });
                                p.flush_outbox(&self.wayland, ring);
                            }
                        }
                    }
                    if let Some(ctrl) = &self.control_server {
                        ctrl.broadcast_event(&WmEvent::FocusChanged { window: current });
                    }
                    self.screens.mark_redraw_all();
                }
                WmEffect::WorkspaceChanged { output, workspace } => {
                    if let Some(ctrl) = &self.control_server {
                        ctrl.broadcast_event(&WmEvent::WorkspaceChanged { output, workspace });
                    }
                    self.screens.mark_redraw(output);
                }
                WmEffect::ProjectionChanged { output, projection } => {
                    let output_ids = self.screens.output_ids();
                    match projection {
                        CameraProjection::Perspective => {
                            for out_id in &output_ids {
                                if !self.user_orbited_3d.contains(out_id) {
                                    if let Some(screen) = self.screens.get_mut(*out_id) {
                                        if screen.camera.projection == CameraProjection::Ortho {
                                            // Seed a straight-on perspective pose that matches
                                            // the current ortho view 1:1 so `step_camera` swoops
                                            // smoothly into the angled 3D landing view.
                                            let vis_h = screen.logical_size.1
                                                / screen.camera.zoom.max(0.08);
                                            screen.camera.projection =
                                                CameraProjection::Perspective;
                                            screen.camera.yaw = 0.0;
                                            screen.camera.pitch = 0.0;
                                            screen.camera.zoom = 1.0;
                                            screen.camera.distance =
                                                perspective_ortho_equivalent_distance(
                                                    vis_h,
                                                    screen.camera.fov_y,
                                                );
                                        }
                                    }
                                }
                                self.sync_output_camera_target(*out_id);
                                if !self.live_config.anim.enabled {
                                    if let Some(screen) = self.screens.get_mut(*out_id) {
                                        screen.snap_camera();
                                    }
                                }
                                self.screens.mark_redraw(*out_id);
                            }
                        }
                        CameraProjection::Ortho => {
                            self.user_orbited_3d.clear();
                            for out_id in &output_ids {
                                self.sync_output_camera_target(*out_id);
                                if !self.live_config.anim.enabled {
                                    if let Some(screen) = self.screens.get_mut(*out_id) {
                                        screen.snap_camera();
                                    }
                                }
                                self.screens.mark_redraw(*out_id);
                            }
                        }
                    }
                    if let Some(ctrl) = &self.control_server {
                        ctrl.broadcast_event(&WmEvent::ProjectionChanged { output, projection });
                    }
                }
                WmEffect::OverviewChanged { output, overview } => {
                    self.sync_output_camera_target(output);
                    if !self.live_config.anim.enabled {
                        if let Some(screen) = self.screens.get_mut(output) {
                            screen.snap_camera();
                        }
                    }
                    if let Some(ctrl) = &self.control_server {
                        ctrl.broadcast_event(&WmEvent::OverviewChanged { output, overview });
                    }
                    self.screens.mark_redraw(output);
                }
                WmEffect::WorkingAreaChanged { output, .. } | WmEffect::Damage { output } => {
                    self.screens.mark_redraw(output);
                }
            }
        }
    }

    /// Compute and apply the framed `target_camera` for `out_id` based on current projection,
    /// overview / Fit-All state, dock exclusive zone (`working_area`), and live `ComposeConfig`.
    fn sync_output_camera_target(&mut self, out_id: OutputId) {
        let Some(out) = self.wm.outputs.get(&out_id) else {
            return;
        };
        if self.wm.active_output_anchor(out_id).is_none() {
            return;
        }
        let overview = out.overview;
        let overview_fit_all = out.overview_fit_all;
        let proj = self.wm.projection;
        let wa = self.wm.working_area(out_id);
        let compose_cfg = self.live_config.compose.clone();
        let user_orbited = self.user_orbited_3d.contains(&out_id);

        let Some(screen_ref) = self.screens.get(out_id) else {
            return;
        };
        let logical_size = screen_ref.logical_size;
        let fov_y = screen_ref.target_camera.fov_y;
        let cur_yaw = screen_ref.target_camera.yaw;
        let cur_pitch = screen_ref.target_camera.pitch;
        let cur_distance = screen_ref.target_camera.distance;

        match proj {
            CameraProjection::Ortho => {
                let (target, zoom) = if overview && overview_fit_all {
                    compute_fit_all_ortho(
                        &self.wm,
                        out_id,
                        logical_size,
                        wa,
                        compose_cfg.fit_all_min_zoom,
                    )
                } else {
                    compute_ortho_camera(
                        &self.wm,
                        out_id,
                        logical_size,
                        wa,
                        overview,
                        compose_cfg.overview_zoom,
                    )
                };
                if let Some(screen) = self.screens.get_mut(out_id) {
                    screen.target_camera.projection = CameraProjection::Ortho;
                    screen.target_camera.target = target;
                    screen.target_camera.zoom = zoom;
                }
            }
            CameraProjection::Perspective => {
                if overview && overview_fit_all {
                    let (yaw, pitch) = if user_orbited {
                        (cur_yaw, cur_pitch)
                    } else {
                        (
                            compose_cfg.perspective_yaw_deg.to_radians(),
                            compose_cfg.perspective_pitch_deg.to_radians(),
                        )
                    };
                    let (target, distance) = compute_fit_all_perspective(
                        &self.wm,
                        out_id,
                        logical_size,
                        wa,
                        yaw,
                        pitch,
                        fov_y,
                        compose_cfg.fit_all_min_zoom,
                    );
                    if let Some(screen) = self.screens.get_mut(out_id) {
                        screen.target_camera.projection = CameraProjection::Perspective;
                        screen.target_camera.zoom = 1.0;
                        screen.target_camera.yaw = yaw;
                        screen.target_camera.pitch = pitch;
                        screen.target_camera.distance = distance;
                        screen.target_camera.target = target;
                    }
                } else if user_orbited {
                    let target = compute_perspective_target(
                        &self.wm,
                        out_id,
                        logical_size,
                        wa,
                        cur_yaw,
                        cur_pitch,
                        cur_distance,
                        fov_y,
                    );
                    if let Some(screen) = self.screens.get_mut(out_id) {
                        screen.target_camera.projection = CameraProjection::Perspective;
                        screen.target_camera.zoom = 1.0;
                        screen.target_camera.target = target;
                    }
                } else {
                    let landing = compute_perspective_landing(
                        &self.wm,
                        out_id,
                        logical_size,
                        wa,
                        &compose_cfg,
                        fov_y,
                    );
                    if let Some(screen) = self.screens.get_mut(out_id) {
                        let near = screen.target_camera.near;
                        let far = screen.target_camera.far;
                        screen.target_camera = landing;
                        screen.target_camera.near = near;
                        screen.target_camera.far = far;
                    }
                }
            }
        }
    }

    fn step_animations(&mut self, dt_secs: f32) -> bool {
        let anim_enabled = self.live_config.anim.enabled;
        let dt = dt_secs.clamp(0.0, 0.1);
        let mut animating = if anim_enabled {
            // `WmState::tick` is the single owner of workspace `view_offset` easing and re-placement.
            let wm_moved = self.wm.tick(dt);
            if wm_moved {
                self.drain_wm_effects();
            }
            wm_moved
                | self
                    .animator
                    .sync_and_step(&self.wm, dt, self.drag.active_window())
        } else {
            if self.wm.snap_views() {
                self.drain_wm_effects();
            }
            self.animator.snap_all(&self.wm);
            false
        };

        // Sync each output's target camera to the active workspace's framing (Ortho 1:1, standard
        // overview, Fit-All / Fit-Most overview, or angled 3D Perspective landing).
        let output_ids = self.screens.output_ids();
        for out_id in output_ids {
            self.sync_output_camera_target(out_id);
            if let Some(screen) = self.screens.get_mut(out_id) {
                if anim_enabled {
                    if screen.step_camera(dt) {
                        animating = true;
                    }
                } else {
                    screen.snap_camera();
                }
            }
        }

        animating
    }

    fn render_offscreen_providers(&mut self) -> bool {
        // Avoid accumulating unresolved `GpuProfiler` timestamp queries on minimized 0x0 windows
        // where `render_output` skips presenting and never calls `end_frame()`.
        let any_visible_output = self.screens.output_ids().into_iter().any(|out_id| {
            self.screens.get(out_id).is_some_and(|s| {
                let sz = s.window.inner_size();
                sz.width > 0 && sz.height > 0
            })
        });
        if !any_visible_output {
            return false;
        }
        let (Some(gpu), Some(compositor)) = (self.gpu.as_ref(), self.compositor.as_mut()) else {
            return false;
        };
        let elapsed = self.start_time.elapsed().as_secs_f32();
        let mut rendered_any = false;
        for provider in self.providers.values_mut() {
            if provider.render_offscreen(gpu, compositor, elapsed) {
                rendered_any = true;
            }
        }
        rendered_any
    }

    fn build_hud_for_output(
        &mut self,
        output_id: OutputId,
    ) -> Vec<(LayerSurfaceId, Rect2D, UiDrawList)> {
        let Some(out) = self.wm.outputs.get(&output_id) else {
            return Vec::new();
        };
        let (_working_area, placed_layers) = self.wm.layers_for_output(output_id);
        let hud_ids = self.output_huds.get(&output_id).copied();

        let focused_title = self
            .wm
            .seat
            .keyboard_focus
            .and_then(|wid| self.wm.windows.get(&wid))
            .map_or_else(|| "No window".to_owned(), |w| w.title.clone());
        let projection_label = match self.wm.projection {
            CameraProjection::Ortho => "Ortho 2D".to_owned(),
            CameraProjection::Perspective => "3D Stage".to_owned(),
        };
        let workspaces_summary: Vec<(u64, String, bool, bool)> = out
            .workspaces
            .iter()
            .filter_map(|ws_id| {
                let ws = self.wm.workspaces.get(ws_id)?;
                let urgent = ws
                    .layout
                    .windows()
                    .into_iter()
                    .chain(ws.floating.iter().copied())
                    .any(|wid| self.wm.windows.get(&wid).is_some_and(|w| w.flags.urgent));
                Some((
                    ws.id.0,
                    ws.name.clone(),
                    *ws_id == out.active_workspace,
                    urgent,
                ))
            })
            .collect();

        let now = Instant::now();
        let mut surfaces = collect_dock_surfaces(&self.wm, output_id, |win| {
            let provider = self.providers.get(&win.surface);
            let kind = provider_kind_badge(provider, &win.app_id);
            let badge = local_terminal_badge(&self.fleet, provider, &win.title);
            (kind, badge)
        });
        for entry in &mut surfaces {
            entry.kill_armed_progress = self
                .kill_arm
                .window_progress(WindowId(entry.window_id), now);
        }
        let total_surfaces = surfaces.len();
        let hidden_terminals = self.build_hidden_terminal_entries(now);
        let total_hidden = hidden_terminals.len();

        let dock_cfg = self.dock.config().clone();
        let dock_model = DockSidebarModel {
            side: dock_cfg.side,
            output_name: out.name.clone(),
            workspaces: workspaces_summary,
            focused_title,
            projection_label,
            overview: out.overview,
            fit_all_overview: out.overview && out.overview_fit_all,
            minimap_visible: dock_cfg.minimap_visible,
            settings_open: self.settings.is_open(),
            window_count: self.wm.windows.len(),
            notice: self.status_bar_notice(),
            surfaces,
            surface_scroll: self.dock.surface_scroll(),
            hidden_terminals,
            hidden_scroll: self.dock.hidden_scroll(),
            moving: self.dock.is_moving(),
            resizing: self.dock.is_resizing(),
        };

        let minimap_workspaces: Vec<MinimapWorkspace> = out
            .workspaces
            .iter()
            .filter_map(|ws_id| {
                let ws = self.wm.workspaces.get(ws_id)?;
                let windows = ws
                    .layout
                    .windows()
                    .into_iter()
                    .chain(ws.floating.iter().copied())
                    .filter_map(|wid| {
                        let w = self.wm.windows.get(&wid)?;
                        Some(MinimapWindow {
                            window_id: wid.0,
                            rect: [
                                w.local_rect.x,
                                w.local_rect.y,
                                w.local_rect.width,
                                w.local_rect.height,
                            ],
                            focused: w.flags.focused,
                            urgent: w.flags.urgent,
                        })
                    })
                    .collect();
                Some(MinimapWorkspace {
                    workspace_id: ws.id.0,
                    name: ws.name.clone(),
                    active: *ws_id == out.active_workspace,
                    view_offset: ws.view_offset,
                    view_width: out.logical_size.0,
                    windows,
                })
            })
            .collect();
        let minimap_model = MinimapModel {
            workspaces: minimap_workspaces,
        };

        let mut built = Vec::with_capacity(placed_layers.len());
        for placed in placed_layers {
            if !matches!(placed.layer, LayerZ::Top | LayerZ::Overlay) {
                continue;
            }
            let dl = if hud_ids.is_some_and(|ids| ids.dock == placed.id) {
                if dock_cfg.collapsed {
                    self.dock_surface_bounds
                        .insert(output_id, (total_surfaces, 0));
                    self.dock_hidden_bounds.insert(output_id, (total_hidden, 0));
                    build_dock_collapsed_tab(
                        dock_cfg.side,
                        dock_model.notice.is_some(),
                        (placed.rect.width, placed.rect.height),
                        &self.theme,
                    )
                } else {
                    let (dl, caps) = build_dock_sidebar_with_capacities(
                        &dock_model,
                        (placed.rect.width, placed.rect.height),
                        &self.theme,
                    );
                    self.dock_surface_bounds
                        .insert(output_id, (total_surfaces, caps.open_surfaces));
                    self.dock_hidden_bounds
                        .insert(output_id, (total_hidden, caps.hidden_terminals));
                    self.dock.clamp_scroll(total_surfaces, caps.open_surfaces);
                    self.dock
                        .clamp_hidden_scroll(total_hidden, caps.hidden_terminals);
                    dl
                }
            } else if hud_ids.is_some_and(|ids| ids.minimap == placed.id) {
                self.ui_plugins.build_minimap(
                    &minimap_model,
                    (placed.rect.width, placed.rect.height),
                    &self.theme,
                )
            } else {
                UiDrawList::new(placed.rect.width, placed.rect.height)
            };
            built.push((placed.id, placed.rect, dl));
        }

        // Top-of-stack overlays on the active output:
        // PerfHud -> live UiTemplates -> floating Settings window -> Command Palette (topmost).
        let active_output = self.active_overlay_output();

        // Native `glyph-ui` PerfHud card (`Mod+F1` / `SetDebugOverlay { perf_hud: true }`).
        if self.debug_overlay.perf_hud && active_output == Some(output_id) {
            let inputs = self.build_inspect_inputs_readonly();
            let telemetry = self.build_inspect_telemetry();
            let perf_model = self.metrics.build_perf_hud_model(&inputs, &telemetry);
            let dl = self
                .ui_plugins
                .build_perf_hud(&perf_model, out.logical_size, &self.theme);
            self.perf_hud_draws.insert(output_id, dl.clone());
            built.push((
                self.perf_hud_layer,
                Rect2D::new(0.0, 0.0, out.logical_size.0, out.logical_size.1),
                dl,
            ));
        } else {
            self.perf_hud_draws.remove(&output_id);
        }

        // Live declarative `UiTemplate` overlay cards (Tier 3a).
        if !self.templates.is_empty() && active_output == Some(output_id) {
            let output_size = out.logical_size;
            let inspect_json = self.build_inspect_json(true);
            let mut rendered = Vec::with_capacity(self.templates.len());
            for (id, (layer_id, tpl)) in &self.templates {
                match tpl.render(&inspect_json, output_size, &self.theme) {
                    Ok(Some((rect, dl))) => {
                        let r = Rect2D::new(rect[0], rect[1], rect[2], rect[3]);
                        built.push((*layer_id, r, dl.clone()));
                        rendered.push(RenderedTemplate {
                            id: id.clone(),
                            layer_id: *layer_id,
                            rect: r,
                            draw_list: dl,
                        });
                    }
                    Ok(None) => {}
                    Err(err) => {
                        log::warn!("glyph-host: template '{id}' render failed: {err}");
                    }
                }
            }
            if rendered.is_empty() {
                self.template_draws.remove(&output_id);
            } else {
                self.template_draws.insert(output_id, rendered);
            }
        } else {
            self.template_draws.remove(&output_id);
        }

        // Native floating two-pane Stage Settings window (`Mod+,`).
        if self.settings.is_open() && active_output == Some(output_id) {
            let (rect, dl) = self.settings.build_draw_list(
                out.logical_size,
                &self.live_config,
                &self.keybinds,
                &self.theme,
                self.config_path.as_deref(),
            );
            built.push((self.settings_layer, rect, dl));
        }

        // Command palette: topmost modal overlay, centered on the active output.
        if self.palette.is_open() && active_output == Some(output_id) {
            let rect = palette_rect(out.logical_size);
            let dl = self.ui_plugins.build_palette(
                &self.palette.model(),
                (rect.width, rect.height),
                &self.theme,
            );
            built.push((self.palette_layer, rect, dl));
        }
        self.flush_plugin_runtime_events();
        built
    }

    fn active_overlay_output(&self) -> Option<OutputId> {
        self.wm
            .seat
            .active_output
            .or_else(|| self.screens.output_ids().first().copied())
    }

    fn status_bar_notice(&self) -> Option<(String, [f32; 4])> {
        let now = Instant::now();
        if let Some(target) = self.kill_arm.armed_target(now) {
            let secs = self.kill_arm.remaining_secs_ceil(now).unwrap_or(1);
            let label = match target {
                ArmedKillTarget::Window(_) => {
                    let shortcut = self.keybinds.display_for(KeybindAction::KillFocused);
                    format!("KILL: {shortcut} ({secs}s)")
                }
                ArmedKillTarget::HiddenTerminal(_) => format!("KILL HIDDEN: × ({secs}s)"),
            };
            return Some((label, [0.98, 0.42, 0.14, 1.0]));
        }
        if !self.shader_errors.is_empty() {
            let label = if self.shader_errors.len() == 1 {
                "SHD ERR".to_owned()
            } else {
                format!("SHD ERR ({})", self.shader_errors.len())
            };
            return Some((label, [0.96, 0.34, 0.28, 1.0]));
        }
        if self.ui_plugins.last_error().is_some() {
            return Some(("PLG ERR".to_owned(), [0.96, 0.34, 0.28, 1.0]));
        }
        if self.config_error.is_some() {
            return Some(("CFG ERR".to_owned(), [0.96, 0.68, 0.24, 1.0]));
        }
        if let Some(transient) = self.diagnostics.notice() {
            return Some(transient);
        }
        let best_probe = self
            .probes
            .values()
            .filter(|p| p.active && !p.label.trim().is_empty())
            .max_by_key(|p| match p.compiled.rule().severity {
                ProbeSeverity::Error => 3u8,
                ProbeSeverity::Warn => 2u8,
                ProbeSeverity::Info => 1u8,
            });
        if let Some(p) = best_probe {
            let mut text = p.label.trim().to_owned();
            if text.chars().count() > 24 {
                text = text.chars().take(23).collect::<String>() + "…";
            }
            return Some((text, p.color));
        }
        None
    }

    fn build_inspect_inputs_readonly(&self) -> InspectInputs {
        let dmabuf_frames: u64 = self
            .providers
            .values()
            .map(HostProvider::dmabuf_frames_presented)
            .sum();
        let shm_frames: u64 = self
            .providers
            .values()
            .map(HostProvider::shm_frames_presented)
            .sum();
        let adapters = if self.fleet.is_enabled() {
            vec!["fleet".to_owned()]
        } else {
            Vec::new()
        };
        InspectInputs {
            window_count: self.wm.windows.len(),
            output_count: self.wm.outputs.len(),
            workspace_count: self.wm.workspaces.len(),
            providers: ProviderCounts::count(self.providers.values()),
            gpu_textures: self
                .compositor
                .as_ref()
                .map_or(0, StageCompositor::texture_count),
            dmabuf_enabled: self.wayland.dmabuf_enabled(),
            dmabuf_frames,
            shm_frames,
            tracked_apps: self.launcher.registry().active_count(),
            cached_apps: self.launcher.cached_entries().len(),
            adapters,
        }
    }

    fn build_inspect_inputs(&mut self) -> InspectInputs {
        self.reap_tracked_apps();
        self.build_inspect_inputs_readonly()
    }

    fn build_inspect_telemetry(&self) -> InspectTelemetry {
        let mut telemetry = InspectTelemetry {
            compose_stats: self
                .compositor
                .as_ref()
                .map_or_default(StageCompositor::stats),
            gpu_memory: self
                .compositor
                .as_ref()
                .map_or_default(StageCompositor::gpu_memory_stats),
            device_memory: None,
            gpu_passes_ms: self
                .compositor
                .as_ref()
                .map_or_else(BTreeMap::new, StageCompositor::last_gpu_passes_ms),
            config_gen: self.config_gen,
            shader_gen: self.shader_gen,
            shader_errors: self
                .shader_errors
                .iter()
                .map(|(k, v)| (k.as_str().to_owned(), v.clone()))
                .collect(),
            config_error: self.config_error.clone(),
            plugin_gen: self.ui_plugins.plugin_gen(),
            plugin_generations_loaded: self.ui_plugins.generations_loaded(),
            plugin_error: self.ui_plugins.last_error().map(str::to_owned),
            template_count: self.templates.len(),
            active_probes: self
                .probes
                .values()
                .filter(|p| p.active)
                .map(RegisteredProbe::status)
                .collect(),
            log_path: self.diagnostics.log_path().map(str::to_owned),
            last_error: self.diagnostics.last_error().map(str::to_owned),
            recent_events: self.diagnostics.recent_events(),
        };
        if let Some(gpu) = self.gpu.as_ref() {
            telemetry = telemetry.with_adapter_memory(&gpu.adapter);
        }
        telemetry
    }

    fn build_inspect_json(&self, include_probes: bool) -> serde_json::Value {
        let inputs = self.build_inspect_inputs_readonly();
        let mut telemetry = self.build_inspect_telemetry();
        if !include_probes {
            telemetry.active_probes.clear();
        }
        let snapshot = self.metrics.snapshot_with_telemetry(inputs, telemetry);
        serde_json::to_value(snapshot).unwrap_or(serde_json::Value::Null)
    }

    /// Re-evaluate all registered [`ProbeRule`]s against live `Inspect` telemetry, emitting
    /// `WmEvent::ProbeTriggered` on state transitions. Returns `true` ONLY on `active` state
    /// transitions (never on dynamic label-only changes like `{{total_frames}}` or `{{fps}}`, so
    /// `render_output -> evaluate_probes -> mark_redraw_all` can never self-loop while idle).
    fn evaluate_probes(&mut self) -> bool {
        if self.probes.is_empty() {
            return false;
        }
        let inspect_json = self.build_inspect_json(false);
        let (events, active_transition) =
            evaluate_probe_map(&mut self.probes, &inspect_json, &self.theme);
        if let Some(srv) = self.control_server.as_ref() {
            for ev in &events {
                srv.broadcast_event(ev);
            }
        }
        active_transition
    }

    fn remove_template_by_id(&mut self, id: &str) -> bool {
        let removed = self.templates.remove(id).is_some();
        if removed {
            for draws in self.template_draws.values_mut() {
                draws.retain(|d| d.id != id);
            }
            self.template_draws.retain(|_, draws| !draws.is_empty());
            if let Some(srv) = self.control_server.as_ref() {
                srv.broadcast_event(&WmEvent::TemplateUpdated {
                    id: id.to_owned(),
                    active: false,
                });
            }
        }
        removed
    }

    fn reload_ui_plugin(&mut self, path: Option<&Path>) -> Result<PluginReloadOutcome, String> {
        let res = self.ui_plugins.load_from_path(path);
        match &res {
            Ok(outcome) => {
                // Keep watching synchronized when `--stage-ui-plugin` was configured: retarget on
                // explicit `path` reload, or re-arm after a prior `ResetPlugin`. Leave explicit
                // `--stage-plugin-dir` push mode (where `opts.ui_plugin` is `None`) unwatched so
                // `stage-live-watch.sh` never double-loads two generations per edit.
                let should_watch = (path.is_some() && self.plugin_watcher.is_some())
                    || (self.opts.ui_plugin.is_some() && self.plugin_watcher.is_none());
                if should_watch {
                    let wake = self.make_wake_fn();
                    self.plugin_watcher =
                        PluginFileWatcher::start(self.ui_plugins.active_path(), move || wake());
                }
                if let Some(srv) = self.control_server.as_ref() {
                    srv.broadcast_event(&WmEvent::PluginReloaded {
                        gen: outcome.gen,
                        ok: true,
                        name: Some(outcome.name.clone()),
                        error: None,
                    });
                }
            }
            Err(err) => {
                if let Some(srv) = self.control_server.as_ref() {
                    srv.broadcast_event(&WmEvent::PluginReloaded {
                        gen: self.ui_plugins.plugin_gen(),
                        ok: false,
                        name: self.ui_plugins.active_name().map(str::to_owned),
                        error: Some(err.clone()),
                    });
                }
            }
        }
        self.screens.mark_redraw_all();
        res
    }

    fn flush_plugin_runtime_events(&mut self) {
        let events = self.ui_plugins.take_runtime_events();
        if events.is_empty() {
            return;
        }
        for ev in events {
            if let Some(ref err) = ev.error {
                log::warn!(
                    "glyph-host: UI plugin runtime rollback (gen={}): {err}",
                    ev.gen
                );
            }
            if let Some(srv) = self.control_server.as_ref() {
                srv.broadcast_event(&WmEvent::PluginReloaded {
                    gen: ev.gen,
                    ok: ev.ok,
                    name: ev.name,
                    error: ev.error,
                });
            }
        }
        self.screens.mark_redraw_all();
    }

    fn apply_live_config_inner(
        &mut self,
        next: StageLiveConfig,
        persist: bool,
        clear_cli_wm_mod: bool,
    ) -> Result<u64, String> {
        next.validate()?;
        // Persist FIRST before mutating any in-memory subsystem so a failed `--persist` leaves
        // live WM/animator/compositor state and `GetConfig` 100% consistent. A save refused
        // because the file on disk was rejected still applies live, then reports the refusal.
        let mut save_refused = None;
        if persist {
            let target = self.config_path.clone().ok_or_else(|| {
                "cannot persist live config: no config path configured (pass --stage-config or set XDG_CONFIG_HOME/HOME)".to_owned()
            })?;
            match save_config_unless_rejected(&target, &next, self.config_file_rejected.as_deref())?
            {
                ConfigSave::Saved => {
                    self.config_file_rejected = None;
                    if let Some(watch) = self.watchers.config.as_mut() {
                        if watch.path() == target {
                            watch.record_written_config(&next);
                        }
                    }
                }
                ConfigSave::Refused(why) => save_refused = Some(why),
            }
        }
        let titlebar_height_changed =
            (next.theme.titlebar_height - self.theme.titlebar_height).abs() > 1e-3;
        let dock_changed = next.dock != self.live_config.dock;
        let compose_3d_changed = (next.compose.perspective_yaw_deg
            - self.live_config.compose.perspective_yaw_deg)
            .abs()
            > 1e-4
            || (next.compose.perspective_pitch_deg
                - self.live_config.compose.perspective_pitch_deg)
                .abs()
                > 1e-4
            || (next.compose.perspective_rows - self.live_config.compose.perspective_rows).abs()
                > 1e-4;
        self.wm.apply_config(next.wm.clone())?;
        self.animator.set_config(next.anim.clone())?;
        self.screens
            .set_camera_lerp_rate(next.anim.camera_lerp_rate)?;
        self.theme = next.theme.clone();
        self.dock.set_config(next.dock.clone());
        self.sync_dock_layers_all();
        if dock_changed {
            self.mark_state_dirty();
        }
        if compose_3d_changed {
            self.user_orbited_3d.clear();
        }
        if titlebar_height_changed {
            self.wm.force_reconfigure_all();
        }
        if let Some(comp) = self.compositor.as_mut() {
            comp.set_theme(self.theme.clone());
            comp.set_floor_grid(next.compose.floor_grid);
        }
        if clear_cli_wm_mod {
            self.wm_mod_cli_override = None;
        }
        let effective_wm_mod =
            KeybindRegistry::resolve_wm_mod(self.wm_mod_cli_override, next.keybinds.wm_mod);
        self.keybinds
            .set_wm_mod_and_config(effective_wm_mod, next.keybinds.clone());
        self.palette.refresh_shortcuts(&self.keybinds);
        self.live_config = next;
        self.config_error = self.config_file_rejected.clone();
        self.config_gen = self.config_gen.saturating_add(1);
        if !self.live_config.anim.enabled {
            self.wm.snap_views();
            self.animator.snap_all(&self.wm);
        }
        let output_ids = self.screens.output_ids();
        for out_id in output_ids {
            self.sync_output_camera_target(out_id);
            if !self.live_config.anim.enabled {
                if let Some(screen) = self.screens.get_mut(out_id) {
                    screen.snap_camera();
                }
            }
        }
        if let Some(srv) = self.control_server.as_ref() {
            srv.broadcast_event(&WmEvent::ConfigReloaded {
                gen: self.config_gen,
            });
        }
        self.drain_wm_effects();
        self.screens.mark_redraw_all();
        match save_refused {
            Some(why) => Err(why),
            None => Ok(self.config_gen),
        }
    }

    fn apply_watched_config_text(&mut self, raw: &str, from_initial_boot: bool) {
        match StageLiveConfig::from_json_str(raw).and_then(|cfg| {
            let clear_cli_wm_mod =
                !from_initial_boot && cfg.keybinds.wm_mod != self.live_config.keybinds.wm_mod;
            self.config_file_rejected = None;
            self.apply_live_config_inner(cfg, false, clear_cli_wm_mod)
        }) {
            Ok(gen) => {
                log::info!("glyph-host: live config reloaded (gen={gen})");
            }
            Err(err) => {
                log::warn!("glyph-host: watched config reload rejected: {err}");
                self.config_file_rejected = Some(err.clone());
                self.config_error = Some(err);
                self.screens.mark_redraw_all();
            }
        }
    }

    fn reload_shader_source(
        &mut self,
        shader: StageShaderKind,
        source: ShaderSource,
    ) -> Result<serde_json::Value, String> {
        let gpu = self
            .gpu
            .as_ref()
            .ok_or_else(|| "GPU context not initialized".to_owned())?;
        let comp = self
            .compositor
            .as_mut()
            .ok_or_else(|| "StageCompositor not initialized".to_owned())?;
        let res = match source {
            ShaderSource::Inline(src) => comp.reload_shader(&gpu.device, shader, &src),
            ShaderSource::Path(path_str) => match read_bounded_shader_file(Path::new(&path_str)) {
                Ok(src) => comp.reload_shader(&gpu.device, shader, &src),
                Err(err) => Err(err),
            },
            ShaderSource::ResetBuiltin => comp.reset_shader(&gpu.device, shader),
        };
        match res {
            Ok(report) => {
                self.shader_errors.remove(&shader);
                self.shader_gen = self.shader_gen.saturating_add(1);
                comp.save_pipeline_cache();
                if let Some(srv) = self.control_server.as_ref() {
                    srv.broadcast_event(&WmEvent::ShaderReloaded {
                        shader,
                        gen: self.shader_gen,
                        ok: true,
                        error: None,
                    });
                }
                self.screens.mark_redraw_all();
                Ok(serde_json::json!({
                    "shader": report.shader,
                    "gen": self.shader_gen,
                    "compile_ms": report.compile_ms,
                    "formats_rebuilt": report.formats_rebuilt,
                }))
            }
            Err(err) => {
                self.shader_errors.insert(shader, err.clone());
                if let Some(srv) = self.control_server.as_ref() {
                    srv.broadcast_event(&WmEvent::ShaderReloaded {
                        shader,
                        gen: self.shader_gen,
                        ok: false,
                        error: Some(err.clone()),
                    });
                }
                self.screens.mark_redraw_all();
                Err(err)
            }
        }
    }

    fn set_debug_overlay(&mut self, mut flags: DebugOverlayFlags) {
        if let Some(gpu) = self.gpu.as_mut() {
            if flags.gpu_timestamps {
                if !gpu.enable_profiler() {
                    log::warn!("glyph-host: GPU timestamp profiler unavailable on this adapter");
                    flags.gpu_timestamps = false;
                }
            } else if !self.env_profile_enabled {
                gpu.disable_profiler();
            }
        }
        self.debug_overlay = flags;
        if !flags.perf_hud {
            self.perf_hud_draws.clear();
            self.perf_hud_pointer_captured = false;
        }
        if let Some(comp) = self.compositor.as_mut() {
            comp.set_debug_overlay(flags);
        }
        if let Some(srv) = self.control_server.as_ref() {
            srv.broadcast_event(&WmEvent::DebugOverlayChanged { flags });
        }
        self.screens.mark_redraw_all();
    }

    fn drain_watchers(&mut self) -> bool {
        let mut changed = false;
        let shader_edits = self.watchers.take_changed_shaders();
        for (kind, change) in shader_edits {
            changed = true;
            let source = match change {
                ShaderFileChange::Updated(src) => ShaderSource::Inline(src),
                ShaderFileChange::Removed => ShaderSource::ResetBuiltin,
            };
            if let Err(err) = self.reload_shader_source(kind, source) {
                log::warn!("glyph-host: live shader {:?} reload failed: {err}", kind);
            }
        }
        if let Some(raw_cfg) = self.watchers.take_changed_config() {
            changed = true;
            self.apply_watched_config_text(&raw_cfg, false);
        }
        if self
            .plugin_watcher
            .as_ref()
            .is_some_and(PluginFileWatcher::take_changed)
        {
            changed = true;
            if let Err(err) = self.reload_ui_plugin(None) {
                log::warn!("glyph-host: watched UI plugin reload failed: {err}");
            }
        }
        changed
    }

    fn build_surface_tree(&self) -> serde_json::Value {
        let outputs: Vec<serde_json::Value> = self
            .wm
            .outputs
            .values()
            .map(|out| {
                let (working_area, _) = self.wm.layers_for_output(out.id);
                let hud_ids = self.output_huds.get(&out.id).copied();
                let mut hud_layers: Vec<serde_json::Value> = self
                    .hud_hit_regions
                    .get(&out.id)
                    .into_iter()
                    .flatten()
                    .map(|hr| {
                        let kind = if hud_ids.is_some_and(|ids| ids.dock == hr.layer_id) {
                            "dock"
                        } else if hud_ids.is_some_and(|ids| ids.minimap == hr.layer_id) {
                            "minimap"
                        } else if hr.layer_id == self.palette_layer {
                            "palette"
                        } else {
                            "hud"
                        };
                        let hit_boxes: Vec<serde_json::Value> = hr
                            .draw_list
                            .hit_boxes
                            .iter()
                            .map(|hb| {
                                serde_json::json!({
                                    "id": hb.id,
                                    "rect": hb.rect,
                                })
                            })
                            .collect();
                        serde_json::json!({
                            "layer_id": hr.layer_id.0,
                            "kind": kind,
                            "rect": [hr.rect.x, hr.rect.y, hr.rect.width, hr.rect.height],
                            "rects": hr.draw_list.rects.len(),
                            "texts": hr.draw_list.texts.len(),
                            "hit_boxes": hit_boxes,
                        })
                    })
                    .collect();
                if let Some(perf_dl) = self.perf_hud_draws.get(&out.id) {
                    let card_rect = perf_dl
                        .rects
                        .first()
                        .map_or([0.0, 0.0, out.logical_size.0, out.logical_size.1], |r| r.rect);
                    let hit_boxes: Vec<serde_json::Value> = perf_dl
                        .hit_boxes
                        .iter()
                        .map(|hb| serde_json::json!({ "id": hb.id, "rect": hb.rect }))
                        .collect();
                    hud_layers.push(serde_json::json!({
                        "layer_id": self.perf_hud_layer.0,
                        "kind": "perf_hud",
                        "rect": card_rect,
                        "rects": perf_dl.rects.len(),
                        "texts": perf_dl.texts.len(),
                        "hit_boxes": hit_boxes,
                    }));
                }
                if let Some(tpl_draws) = self.template_draws.get(&out.id) {
                    for rt in tpl_draws {
                        let hit_boxes: Vec<serde_json::Value> = rt
                            .draw_list
                            .hit_boxes
                            .iter()
                            .map(|hb| serde_json::json!({ "id": hb.id, "rect": hb.rect }))
                            .collect();
                        hud_layers.push(serde_json::json!({
                            "layer_id": rt.layer_id.0,
                            "kind": "template",
                            "template_id": rt.id,
                            "rect": [rt.rect.x, rt.rect.y, rt.rect.width, rt.rect.height],
                            "rects": rt.draw_list.rects.len(),
                            "texts": rt.draw_list.texts.len(),
                            "hit_boxes": hit_boxes,
                        }));
                    }
                }
                let active_out = self
                    .wm
                    .seat
                    .active_output
                    .or_else(|| self.screens.output_ids().first().copied());
                if self.settings.is_open() && active_out == Some(out.id) {
                    let srect = self.settings.rect(out.logical_size);
                    hud_layers.push(serde_json::json!({
                        "layer_id": self.settings_layer.0,
                        "kind": "settings",
                        "tab": self.settings.active_tab().id(),
                        "recording": self.settings.is_recording(),
                        "rect": [srect.x, srect.y, srect.width, srect.height],
                    }));
                }

                let workspaces: Vec<serde_json::Value> = out
                    .workspaces
                    .iter()
                    .filter_map(|ws_id| {
                        let ws = self.wm.workspaces.get(ws_id)?;
                        let windows: Vec<serde_json::Value> = ws
                            .layout
                            .windows()
                            .into_iter()
                            .chain(ws.floating.iter().copied())
                            .filter_map(|wid| {
                                let w = self.wm.windows.get(&wid)?;
                                let anim = self.animator.visual_window(w);
                                let provider = self.providers.get(&w.surface);
                                let provider_kind = match provider {
                                    Some(HostProvider::Terminal(_)) => "terminal",
                                    Some(HostProvider::Scene3D(_)) => "scene3d",
                                    Some(HostProvider::Wayland(_)) => "wayland",
                                    Some(HostProvider::ExternalRing(_)) => "external_ring",
                                    Some(HostProvider::RemoteStream(_)) => "remote_stream",
                                    None => "none",
                                };
                                let texture = provider.and_then(|p| {
                                    let desc = p.as_provider().external_texture()?;
                                    Some(serde_json::json!({
                                        "texture_id": desc.texture_id,
                                        "size_px": [desc.width, desc.height],
                                        "expect_px": [desc.expect_px.0, desc.expect_px.1],
                                        "premultiplied": desc.premultiplied,
                                        "src_rect": p.as_provider().texture_src_rect(),
                                    }))
                                });
                                let terminal = match provider {
                                    Some(HostProvider::Terminal(t)) => {
                                        let scr = provider
                                            .and_then(|p| p.as_provider().cell_screen());
                                        Some(serde_json::json!({
                                            "termd_id": t.termd_id(),
                                            "cols": scr.as_ref().map_or(0, |s| s.cols),
                                            "rows": scr.as_ref().map_or(0, |s| s.rows),
                                            "generation": scr.as_ref().map_or(0, |s| s.generation),
                                        }))
                                    }
                                    _ => None,
                                };
                                let wayland = match provider {
                                    Some(HostProvider::Wayland(_)) => Some(serde_json::json!({
                                        "overlay_count": provider.map_or(0, |p| p.overlays().len()),
                                        "dmabuf_frames": provider.map_or(0, HostProvider::dmabuf_frames_presented),
                                        "shm_frames": provider.map_or(0, HostProvider::shm_frames_presented),
                                    })),
                                    _ => None,
                                };
                                Some(serde_json::json!({
                                    "id": w.id.0,
                                    "surface_id": w.surface.0,
                                    "title": w.title,
                                    "app_id": w.app_id,
                                    "visible": w.visible,
                                    "floating": ws.floating.contains(&wid),
                                    "focused": w.flags.focused,
                                    "urgent": w.flags.urgent,
                                    "fullscreen": w.flags.fullscreen,
                                    "local_rect": [w.local_rect.x, w.local_rect.y, w.local_rect.width, w.local_rect.height],
                                    "pose_translation": w.pose.translation.to_array(),
                                    "animated_translation": anim.transform.translation.to_array(),
                                    "bounds": [anim.bounds.width, anim.bounds.height, anim.bounds.depth],
                                    "has_clip": anim.clip.is_some(),
                                    "opacity": anim.opacity,
                                    "provider_kind": provider_kind,
                                    "texture": texture,
                                    "terminal": terminal,
                                    "wayland": wayland,
                                }))
                            })
                            .collect();
                        Some(serde_json::json!({
                            "id": ws.id.0,
                            "name": ws.name,
                            "active": *ws_id == out.active_workspace,
                            "view_offset": ws.view_offset,
                            "target_view_offset": ws.target_view_offset,
                            "fullscreen_window": ws.fullscreen_window.map(|w| w.0),
                            "windows": windows,
                        }))
                    })
                    .collect();
                serde_json::json!({
                    "id": out.id.0,
                    "name": out.name,
                    "logical_size": [out.logical_size.0, out.logical_size.1],
                    "scale_factor": out.scale_factor,
                    "position": [out.position.0, out.position.1],
                    "active_workspace": out.active_workspace.0,
                    "overview": out.overview,
                    "projection": self.wm.projection,
                    "working_area": [working_area.x, working_area.y, working_area.width, working_area.height],
                    "workspaces": workspaces,
                    "hud_layers": hud_layers,
                })
            })
            .collect();
        let now = Instant::now();
        let hidden_terminals: Vec<serde_json::Value> = self
            .build_hidden_terminal_entries(now)
            .into_iter()
            .map(|h| {
                serde_json::json!({
                    "termd_id": h.termd_id,
                    "title": h.title,
                    "subtitle": h.subtitle,
                    "kill_armed_progress": h.kill_armed_progress,
                })
            })
            .collect();
        serde_json::json!({
            "active_output": self.wm.seat.active_output.map(|o| o.0),
            "keyboard_focus": self.wm.seat.keyboard_focus.map(|w| w.0),
            "debug_overlay": self.debug_overlay,
            "hidden_terminals": hidden_terminals,
            "outputs": outputs,
        })
    }

    fn capture_output_png(
        &mut self,
        output_id: Option<OutputId>,
        path_str: &str,
    ) -> Result<serde_json::Value, String> {
        let target_out = output_id
            .or(self.wm.seat.active_output)
            .or_else(|| self.screens.output_ids().first().copied())
            .ok_or_else(|| "no active output available for capture".to_owned())?;
        // Validate output and GPU readiness BEFORE creating any parent directories on disk.
        let (width, height, scale_factor, camera) = {
            let Some(out) = self.wm.outputs.get(&target_out) else {
                return Err(format!("unknown output {}", target_out.0));
            };
            if let Some(scr) = self.screens.get(target_out) {
                let (pw, ph) = scr.physical_size();
                (pw.max(1), ph.max(1), scr.scale_factor.max(0.5), scr.camera)
            } else {
                let sf = out.scale_factor.max(0.5);
                (
                    (out.logical_size.0 * sf).round().max(1.0) as u32,
                    (out.logical_size.1 * sf).round().max(1.0) as u32,
                    sf,
                    default_camera_for_viewport(out.logical_size),
                )
            }
        };
        if self.gpu.is_none() || self.compositor.is_none() {
            return Err("GPU compositor not initialized".to_owned());
        }

        let path = PathBuf::from(path_str);
        verify_capture_target_path(&path)?;

        let built_huds = self.build_hud_for_output(target_out);
        let prepared = self.prepare_output_windows(target_out);
        let drag_hint = self.drag.drag_hint_for_output(target_out, &self.wm);
        let clear_color = self.live_config.compose.clear_color;

        let window_draws = Self::build_window_draws(&prepared, self.theme.bg_panel.0);
        let hud_draws: Vec<HudLayerDraw<'_>> = built_huds
            .iter()
            .map(|(layer_id, rect, dl)| HudLayerDraw {
                layer_id: *layer_id,
                rect: *rect,
                draw_list: dl,
            })
            .collect();
        let compose_frame = ComposeFrame {
            output_id: target_out,
            camera,
            clear_color,
            windows: &window_draws,
            hud_layers: &hud_draws,
            drag_hint,
            glyph_mode: None,
        };
        let (Some(gpu), Some(compositor)) = (self.gpu.as_ref(), self.compositor.as_mut()) else {
            return Err("GPU compositor not initialized".to_owned());
        };
        let rgba = compositor.try_render_to_rgba_scaled(
            gpu,
            width,
            height,
            scale_factor,
            &compose_frame,
        )?;
        let bytes = write_png_atomic(&path, width, height, rgba)?;
        Ok(serde_json::json!({
            "output_id": target_out.0,
            "path": path.display().to_string(),
            "width": width,
            "height": height,
            "scale_factor": scale_factor,
            "bytes": bytes,
        }))
    }

    fn prepare_output_windows(&mut self, output_id: OutputId) -> Vec<PreparedWindow> {
        let Some(out) = self.wm.outputs.get(&output_id) else {
            return Vec::new();
        };
        let ws_ids: Vec<WorkspaceId> =
            if out.overview || self.wm.projection == CameraProjection::Perspective {
                out.workspaces.clone()
            } else {
                vec![out.active_workspace]
            };

        let now = Instant::now();
        let mut prepared = Vec::new();
        for ws_id in ws_ids {
            let Some(ws) = self.wm.workspaces.get(&ws_id) else {
                continue;
            };
            for win_id in ws
                .layout
                .windows()
                .into_iter()
                .chain(ws.floating.iter().copied())
            {
                let Some(win) = self.wm.windows.get(&win_id) else {
                    continue;
                };
                if !win.visible {
                    continue;
                }
                let tabs: Vec<(u64, String, bool)> = self
                    .wm
                    .tab_siblings(win.id)
                    .into_iter()
                    .filter_map(|tid| {
                        let tw = self.wm.windows.get(&tid)?;
                        Some((tid.0, tw.title.clone(), tid == win.id))
                    })
                    .collect();
                let status_badge =
                    local_terminal_badge(&self.fleet, self.providers.get(&win.surface), &win.title);
                let title_model = TitleBarModel {
                    window_id: win.id.0,
                    title: win.title.clone(),
                    app_id: win.app_id.clone(),
                    focused: win.flags.focused,
                    urgent: win.flags.urgent,
                    tabs,
                    status_badge,
                };
                let anim = self.animator.visual_window(win);
                let title_bar =
                    self.ui_plugins
                        .build_title_bar(&title_model, anim.bounds.width, &self.theme);
                self.window_titlebars.insert(win.id, title_bar.clone());
                let (screen, texture, src_rect, overlays) = match self.providers.get(&win.surface) {
                    Some(slot) => {
                        let s = slot.as_provider().cell_screen().zip(slot.cell_size());
                        let t = slot.as_provider().external_texture();
                        let sr = slot.as_provider().texture_src_rect();
                        let o = slot.overlays();
                        (s, t, sr, o)
                    }
                    None => (None, None, None, Vec::new()),
                };
                let kill_arm_progress = self.kill_arm.window_progress(win.id, now);
                prepared.push(PreparedWindow {
                    id: win.id,
                    transform: anim.transform,
                    bounds: anim.bounds,
                    clip: anim.clip,
                    focused: win.flags.focused,
                    urgent: win.flags.urgent,
                    kill_arm_progress,
                    fullscreen: win.flags.fullscreen,
                    opacity: anim.opacity,
                    title_bar,
                    screen,
                    texture,
                    src_rect,
                    overlays,
                    label: win.title.clone(),
                });
            }
        }
        self.flush_plugin_runtime_events();
        prepared
    }

    fn build_window_draws(
        prepared: &[PreparedWindow],
        placeholder_color: [f32; 4],
    ) -> Vec<WindowDraw<'_>> {
        prepared
            .iter()
            .map(|pw| {
                let content = if let Some((screen, cell_size)) = &pw.screen {
                    WindowContent::Terminal {
                        screen: screen.as_ref(),
                        cell_size: *cell_size,
                        cursor_visible: screen.cursor.visible && pw.focused,
                    }
                } else if let Some(tex) = pw.texture {
                    WindowContent::Texture {
                        texture_id: tex.texture_id,
                        size_px: (tex.width, tex.height),
                        expect_px: tex.expect_px,
                        premultiplied: tex.premultiplied,
                        src_rect: pw.src_rect,
                    }
                } else {
                    WindowContent::Placeholder {
                        color: placeholder_color,
                        label: &pw.label,
                    }
                };
                WindowDraw {
                    id: pw.id,
                    transform: pw.transform,
                    bounds: pw.bounds,
                    clip: pw.clip,
                    focused: pw.focused,
                    urgent: pw.urgent,
                    kill_arm_progress: pw.kill_arm_progress,
                    opacity: pw.opacity,
                    title_bar: (!pw.fullscreen).then_some(&pw.title_bar),
                    content,
                    overlays: &pw.overlays,
                    glyph_mode: None,
                }
            })
            .collect()
    }

    fn render_output(&mut self, output_id: OutputId) {
        if self.screens.get(output_id).is_some_and(|s| {
            let sz = s.window.inner_size();
            sz.width == 0 || sz.height == 0
        }) {
            return;
        }
        let hud_t0 = Instant::now();
        let built_huds = self.build_hud_for_output(output_id);
        // Exclude `perf_hud_layer` (whose bounds cover the whole output) and live `UiTemplate`
        // layers from `hud_hit_regions` so clicks on passive cards pass through to windows
        // underneath; explicit interactive template hit boxes and `close_perf_hud` are handled
        // in `MouseInput`.
        let perf_hud_layer = self.perf_hud_layer;
        let settings_layer = self.settings_layer;
        let hit_regions: Vec<HudHitRegion> = built_huds
            .iter()
            .filter(|(layer_id, _, _)| {
                *layer_id != perf_hud_layer
                    && *layer_id != settings_layer
                    && !self.templates.values().any(|(lid, _)| lid == layer_id)
            })
            .map(|(layer_id, rect, dl)| HudHitRegion {
                layer_id: *layer_id,
                rect: *rect,
                draw_list: dl.clone(),
            })
            .collect();
        self.hud_hit_regions.insert(output_id, hit_regions);

        let prepared = self.prepare_output_windows(output_id);
        let hud_build_ms = hud_t0.elapsed().as_secs_f64() * 1000.0;

        let (Some(gpu), Some(compositor)) = (self.gpu.as_ref(), self.compositor.as_mut()) else {
            return;
        };

        let window_draws = Self::build_window_draws(&prepared, self.theme.bg_panel.0);
        let hud_draws: Vec<HudLayerDraw<'_>> = built_huds
            .iter()
            .map(|(layer_id, rect, dl)| HudLayerDraw {
                layer_id: *layer_id,
                rect: *rect,
                draw_list: dl,
            })
            .collect();

        let Some(screen) = self.screens.get_mut(output_id) else {
            return;
        };

        let acquire_t0 = Instant::now();
        let frame_tex = match screen.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(tex) => tex,
            wgpu::CurrentSurfaceTexture::Suboptimal(tex) => {
                screen.needs_redraw = true;
                tex
            }
            wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                let (w, h) = screen.physical_size();
                screen.reconfigure(gpu, w, h);
                return;
            }
            wgpu::CurrentSurfaceTexture::Timeout
            | wgpu::CurrentSurfaceTexture::Occluded
            | wgpu::CurrentSurfaceTexture::Validation => {
                return;
            }
        };
        let acquire_ms = acquire_t0.elapsed().as_secs_f64() * 1000.0;

        let compose_t0 = Instant::now();
        let color_view = frame_tex
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let (width, height) = screen.physical_size();
        let target = StageTarget {
            color_view: &color_view,
            depth_view: &screen.depth_view,
            color_format: screen.config.format,
            width,
            height,
            scale_factor: screen.scale_factor,
        };
        let drag_hint = self.drag.drag_hint_for_output(output_id, &self.wm);
        let compose_frame = ComposeFrame {
            output_id,
            camera: screen.camera,
            clear_color: self.live_config.compose.clear_color,
            windows: &window_draws,
            hud_layers: &hud_draws,
            drag_hint,
            glyph_mode: None,
        };

        compositor.render(gpu, target, &compose_frame);
        let compose_ms = compose_t0.elapsed().as_secs_f64() * 1000.0;
        if let Some(dump) = compositor.inspect_last_plan() {
            self.last_scene_dumps.insert(output_id, dump);
        }

        let present_t0 = Instant::now();
        gpu.queue.present(frame_tex);
        let present_ms = present_t0.elapsed().as_secs_f64() * 1000.0;
        screen.needs_redraw = false;

        let rel_t0 = Instant::now();
        self.flush_completed_gpu_releases();
        let gpu_release_ms = rel_t0.elapsed().as_secs_f64() * 1000.0;

        let frame_now = Instant::now();
        let dt_ms = self
            .last_output_frame_at
            .insert(output_id, frame_now)
            .map_or(0.0, |prev| {
                frame_now.saturating_duration_since(prev).as_secs_f64() * 1000.0
            });
        let was_continuous = self
            .output_continuous_frame
            .get(&output_id)
            .copied()
            .unwrap_or(false);
        self.output_continuous_frame
            .insert(output_id, self.prev_control_flow_poll);
        let phases = FramePhases {
            tick_ms: std::mem::take(&mut self.last_tick_phase_ms),
            providers_ms: std::mem::take(&mut self.last_providers_phase_ms),
            hud_build_ms,
            acquire_ms,
            compose_ms,
            present_ms,
            gpu_release_ms,
            dt_ms,
            after_idle: !was_continuous,
        };
        self.metrics
            .record_output_frame_phases(output_id, frame_now, phases);
        let active_transition = self.evaluate_probes();
        let all_outputs = self.screens.output_ids();
        if consume_probe_redraw_gate(
            output_id,
            active_transition,
            all_outputs,
            &mut self.probe_redraw_pending,
        ) {
            self.screens.mark_redraw_all();
        }

        // Pace nested Wayland clients at display refresh: complete their frame callbacks
        // and flush immediately so 60/120fps clients never stall a full turn.
        if self.wayland.is_active() {
            let now_ms = self.wayland.now_ms();
            let drawn: Vec<WindowId> = prepared.iter().map(|pw| pw.id).collect();
            for win_id in drawn {
                let Some(sid) = self.wm.windows.get(&win_id).map(|w| w.surface) else {
                    continue;
                };
                if let Some(HostProvider::Wayland(w)) = self.providers.get_mut(&sid) {
                    w.frame_done(now_ms);
                    for cmd in w.take_commands() {
                        self.wayland.send(cmd);
                    }
                }
            }
        }
    }

    fn route_surface_events(&mut self, events: Vec<(SurfaceId, SurfaceInput)>) {
        for (surface, event) in events {
            if let Some(provider) = self.providers.get_mut(&surface) {
                provider
                    .as_provider_mut()
                    .handle_message(CompositorMessage::Input { surface, event });
            }
        }
    }

    fn tick_and_schedule(&mut self, event_loop: &ActiveEventLoop) {
        if !self.prev_control_flow_poll {
            // We woke from an idle `Wait`/`WaitUntil` pause: mark the next frame on every output
            // as `after_idle` so the idle gap never counts as frame-pacing jank.
            self.output_continuous_frame.clear();
        }
        let had_window_event = std::mem::take(&mut self.had_window_event);
        if self.pending_add_output {
            self.pending_add_output = false;
            let size = self.opts.window_size;
            if let Err(err) = self.add_output_window(event_loop, size) {
                log::warn!("glyph-host: failed opening output window: {err}");
            }
        }

        let tick_t0 = Instant::now();
        let now = tick_t0;
        let dt = now
            .duration_since(self.last_tick)
            .as_secs_f32()
            .clamp(0.0, 0.1);
        self.last_tick = now;

        self.reap_tracked_apps();
        let fleet_dirty = self.fleet_dirty.swap(false, Ordering::AcqRel);
        if fleet_dirty && self.palette.is_open() {
            self.hydrate_palette_dynamic();
        }
        self.flush_completed_gpu_releases();
        if let Some(text) = self
            .clipboard
            .as_mut()
            .and_then(HostClipboard::take_host_update)
        {
            self.wayland
                .send(glyph_wayland::WaylandCommand::SetSelection { text });
        }
        let watchers_dirty = self.drain_watchers();
        // Run `drain_control_requests` BEFORE recording this turn's wake so read-only `Inspect`
        // queries on an idle compositor honestly observe `wake_hz == 0.0` rather than counting
        // their own probe wakeup.
        let (ctrl_handled, ctrl_mutated) = self.drain_control_requests();

        let providers_t0 = Instant::now();
        let wayland_events = self.drain_wayland_events();
        let ring_events = self.drain_frame_ring_events();
        let mut wayland_frame_requested = false;
        for provider in self.providers.values_mut() {
            if let HostProvider::Wayland(w) = provider {
                wayland_frame_requested |= w.take_frame_requested();
            }
        }
        // Upload/import frames BEFORE `poll_providers` so failed GPU imports cancel their pending
        // commit/ack before `WmState` observes them.
        let pixels_uploaded = self.upload_provider_pixels();
        let providers_dirty =
            self.poll_providers(dt) || wayland_events || ring_events || wayland_frame_requested;
        self.drain_wm_effects();
        let animating = self.step_animations(dt);
        let offscreen_rendered = self.render_offscreen_providers();
        // Flush immediate outbox commands and any already-completed GPU buffer releases.
        self.flush_provider_outboxes();
        self.flush_completed_gpu_releases();
        let any_provider_animating = self.providers.values().any(HostProvider::is_animating);

        let providers_ms = providers_t0.elapsed().as_secs_f64() * 1000.0;
        let tick_ms = (tick_t0.elapsed().as_secs_f64() * 1000.0 - providers_ms).max(0.0);
        self.last_tick_phase_ms = tick_ms;
        self.last_providers_phase_ms = providers_ms;

        let kill_expired = self.kill_arm.expire_if_due(now);
        let kill_arm_active = self.kill_arm.is_active(now);
        let kill_window_animating = self.kill_arm.is_window_armed(now);

        let mut daemon_dirty = false;
        let daemon_events = self
            .terminal_hub
            .as_ref()
            .map(TerminalHub::poll_daemon_events)
            .unwrap_or_default();
        for ev in daemon_events {
            match ev {
                DaemonEvent::Reconnected { .. } => {
                    self.refresh_hidden_terminals();
                    daemon_dirty = true;
                }
                DaemonEvent::Gone { .. } => {
                    self.cached_termd_list.clear();
                    if matches!(
                        self.kill_arm.armed_target(now),
                        Some(ArmedKillTarget::HiddenTerminal(_))
                    ) {
                        let _ = self.kill_arm.cancel();
                    }
                    daemon_dirty = true;
                }
                _ => {}
            }
        }

        let autosave_ran = self.autosave.take_if_due(now);
        if autosave_ran {
            self.save_state_now();
        }

        let redraw_needed = providers_dirty
            || animating
            || offscreen_rendered
            || pixels_uploaded
            || any_provider_animating
            || fleet_dirty
            || watchers_dirty
            || daemon_dirty
            || kill_expired
            || kill_arm_active;
        if redraw_needed {
            self.screens.mark_redraw_all();
        }

        let only_readonly_control =
            ctrl_handled && !ctrl_mutated && !had_window_event && !redraw_needed && !autosave_ran;
        if !only_readonly_control {
            self.metrics.record_wake(now);
        }

        let will_poll = animating || any_provider_animating || kill_window_animating;
        self.prev_control_flow_poll = will_poll;
        let kill_arm_deadline = self
            .kill_arm
            .next_deadline()
            .map(|d| (now + Duration::from_millis(33)).min(d));
        let wait_deadline = match (self.autosave.next_deadline(), kill_arm_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if will_poll {
            event_loop.set_control_flow(ControlFlow::Poll);
        } else if self.in_flight_gpu_callbacks.load(Ordering::Acquire) > 0 {
            // Bounded short wakeup while a GPU submission completes so `device.poll(Poll)`
            // delivers `on_submitted_work_done` -> `BufferDone` even when the UI goes idle.
            event_loop.set_control_flow(ControlFlow::WaitUntil(now + Duration::from_millis(2)));
        } else if let Some(deadline) = wait_deadline {
            // Bounded wakeup for debounced autosave or active 3s kill-arm countdown (never idle polling).
            event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }
}

impl Drop for StageApp {
    fn drop(&mut self) {
        if self.booted
            && !self.shutting_down
            && !self.persist_disabled
            && !self.wm.outputs.is_empty()
            && self.autosave.is_dirty()
        {
            self.save_state_now();
        }
    }
}

impl ApplicationHandler<HostUserEvent> for StageApp {
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        // Flush any dirty debounced layout before latching `shutting_down` so OS-initiated exits
        // bypassing `CloseRequested` (e.g. macOS Cmd+Q) never drop recent layout changes.
        if self.booted && !self.shutting_down && self.autosave.is_dirty() {
            self.save_state_now();
        }
        self.shutting_down = true;
        if let Some(gpu) = self.gpu.as_ref() {
            if self.in_flight_gpu_callbacks.load(Ordering::Acquire) > 0 {
                let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
            }
        }
        self.flush_completed_gpu_releases();
        if let Some(comp) = self.compositor.as_ref() {
            comp.save_pipeline_cache();
        }
        self.watchers = StageWatchers::default();
        self.plugin_watcher = None;
        // Drop `FleetBridge` and `HostClipboard` (joining worker threads) and every OS window
        // BEFORE winit disconnects `wl_display`.
        self.fleet = FleetBridge::disabled();
        self.clipboard = None;
        self.screens.clear();
    }
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.booted {
            return;
        }
        if let Err(err) = self.boot(event_loop) {
            log::error!("glyph-host: boot failed: {err}");
            self.boot_error = Some(err);
            event_loop.exit();
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _event: HostUserEvent) {
        // `winit` always invokes `about_to_wait` right after delivering `user_event`; deferring
        // `tick_and_schedule` there avoids running two full ticks and 2x-counting `wake_hz`.
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if !self.booted {
            return;
        }
        self.tick_and_schedule(event_loop);
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WinitWindowId,
        event: WindowEvent,
    ) {
        let Some(output_id) = self.screens.output_for_window(window_id) else {
            return;
        };
        self.had_window_event = true;

        match event {
            WindowEvent::CloseRequested => {
                let closing_last = self.screens.len() <= 1;
                if closing_last && self.booted {
                    // Save full layout BEFORE `RemoveOutput` tears down all windows, then latch
                    // `shutting_down` so teardown `CloseSurface` effects and `Drop` never overwrite
                    // the saved state with an empty snapshot.
                    self.save_state_now();
                    self.shutting_down = true;
                }
                if let Some(closed_out) = self.screens.close_window(window_id) {
                    self.hud_hit_regions.remove(&closed_out);
                    self.perf_hud_draws.remove(&closed_out);
                    self.template_draws.remove(&closed_out);
                    self.last_scene_dumps.remove(&closed_out);
                    self.last_output_frame_at.remove(&closed_out);
                    self.output_continuous_frame.remove(&closed_out);
                    self.probe_redraw_pending.remove(&closed_out);
                    self.output_huds.remove(&closed_out);
                    self.dock_surface_bounds.remove(&closed_out);
                    self.dock_hidden_bounds.remove(&closed_out);
                    self.last_cursor.remove(&closed_out);
                    self.metrics.remove_output(closed_out);
                    if self.pointer_output == Some(closed_out) {
                        self.pointer_output = None;
                    }
                    self.drag.cancel();
                    self.dock.clear_output(closed_out);
                    self.settings.on_blur();
                    if self.alt_orbit_drag.is_some_and(|(o, _)| o == closed_out) {
                        self.alt_orbit_drag = None;
                    }
                    self.user_orbited_3d.remove(&closed_out);
                    self.wm.dispatch(WmAction::RemoveOutput(closed_out));
                    if !closing_last {
                        self.mark_state_dirty();
                    }
                    self.drain_wm_effects();
                }
                self.cursor_pos.remove(&window_id);
                if self.screens.is_empty() {
                    event_loop.exit();
                }
            }
            WindowEvent::Focused(true) => {
                self.wm.seat.active_output = Some(output_id);
                if self.booted && self.refresh_hidden_terminals() {
                    self.screens.mark_redraw_all();
                }
                if let Some(cb) = self.clipboard.as_ref() {
                    cb.request_host_sync();
                }
                if let Some(win_id) = self.wm.seat.keyboard_focus {
                    if let Some(surface) = self.wm.windows.get(&win_id).map(|w| w.surface) {
                        if let Some(provider) = self.providers.get_mut(&surface) {
                            provider
                                .as_provider_mut()
                                .handle_message(CompositorMessage::Focus {
                                    surface,
                                    focused: true,
                                });
                        }
                    }
                }
            }
            WindowEvent::Focused(false) => {
                self.modifiers.clear();
                self.swallowed_keys.clear();
                self.left_mouse_down = false;
                self.perf_hud_pointer_captured = false;
                self.template_pointer_captured = false;
                if self.pointer_output == Some(output_id) {
                    self.pointer_output = None;
                }
                self.alt_orbit_drag = None;
                self.drag.cancel();
                self.dock.clear_interaction();
                if self.kill_arm.cancel() {
                    self.screens.mark_redraw_all();
                }
                if self.settings.on_blur() {
                    self.screens.mark_redraw_all();
                }
                self.set_output_cursor(output_id, CursorIcon::Default);
                self.wayland.release_all_keys();
                if let Some(leave) = self.pointer_router.clear_hover() {
                    self.route_surface_events(vec![leave]);
                }
                if let Some(win_id) = self.wm.seat.keyboard_focus {
                    if let Some(surface) = self.wm.windows.get(&win_id).map(|w| w.surface) {
                        if let Some(provider) = self.providers.get_mut(&surface) {
                            provider
                                .as_provider_mut()
                                .handle_message(CompositorMessage::Focus {
                                    surface,
                                    focused: false,
                                });
                        }
                    }
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                if !text.is_empty() {
                    if self.palette.is_open() {
                        let outcome = self.palette.handle_text(&text);
                        self.apply_palette_outcome(event_loop, output_id, outcome);
                        return;
                    }
                    if self.settings.is_recording() {
                        return;
                    }
                    if self.settings.is_open() {
                        let outcome = self.settings.handle_text(&text);
                        self.apply_settings_outcome(outcome);
                        return;
                    }
                    if let Some(win_id) = self.wm.seat.keyboard_focus {
                        if let Some(surface) = self.wm.windows.get(&win_id).map(|w| w.surface) {
                            self.route_surface_events(vec![(surface, SurfaceInput::Paste(text))]);
                            self.screens.mark_redraw(output_id);
                        }
                    }
                }
            }
            WindowEvent::Resized(new_size) => {
                if let Some(gpu) = self.gpu.as_ref() {
                    if let Some((out_id, logical_size, scale)) =
                        self.screens.resize(gpu, window_id, new_size)
                    {
                        self.wayland
                            .send(glyph_wayland::WaylandCommand::SetOutputSize {
                                width: logical_size.0.round().max(1.0) as u32,
                                height: logical_size.1.round().max(1.0) as u32,
                                // `scale: 0` leaves scale untouched here so `set_output_scale`
                                // below does not flip scale `1 -> s` on every resize.
                                scale: 0,
                            });
                        self.wm.dispatch(WmAction::ResizeOutput {
                            output: out_id,
                            logical_size,
                            scale_factor: scale,
                        });
                        self.sync_dock_layers_all();
                        for provider in self.providers.values_mut() {
                            provider.set_scale_factor(scale);
                        }
                        self.wayland.set_output_scale(f64::from(scale));
                        self.drain_wm_effects();
                    }
                }
            }
            WindowEvent::ScaleFactorChanged {
                scale_factor,
                mut inner_size_writer,
            } => {
                if let (Some(gpu), Some(screen)) =
                    (self.gpu.as_ref(), self.screens.get_by_window(window_id))
                {
                    let cur = screen.window.inner_size();
                    let _ = inner_size_writer.request_inner_size(cur);
                    if let Some((out_id, logical_size, scale)) =
                        self.screens
                            .update_scale_factor(gpu, window_id, scale_factor, cur)
                    {
                        self.wm.dispatch(WmAction::ResizeOutput {
                            output: out_id,
                            logical_size,
                            scale_factor: scale,
                        });
                        self.sync_dock_layers_all();
                        for provider in self.providers.values_mut() {
                            provider.set_scale_factor(scale);
                        }
                        self.wayland.set_output_scale(f64::from(scale));
                        self.drain_wm_effects();
                    }
                }
            }
            WindowEvent::ModifiersChanged(new_mods) => {
                self.modifiers.on_modifiers_changed(new_mods.state());
                if self.settings.handle_modifiers(self.modifiers.modifiers()) {
                    self.screens.mark_redraw_all();
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let pressed = event.state == ElementState::Pressed;
                self.modifiers
                    .on_key_event(event.physical_key, &event.logical_key, pressed);
                let mods = self.modifiers.modifiers();
                let code = match event.physical_key {
                    PhysicalKey::Code(c) => Some(c),
                    PhysicalKey::Unidentified(_) => None,
                };
                // Active Settings keybind recording intercepts both press and release BEFORE
                // `swallowed_keys` and BEFORE WM keybinds so any modifier/key combo can be read live.
                if self.settings.is_recording() && !self.palette.is_open() {
                    if let Some(c) = code {
                        if pressed {
                            self.swallowed_keys.insert(c);
                            self.wayland.release_all_keys();
                        } else {
                            self.swallowed_keys.remove(&c);
                        }
                    }
                    let outcome = self.settings.handle_key_event(
                        code,
                        &event.logical_key,
                        event.text.as_deref(),
                        pressed,
                        mods,
                        &self.live_config,
                        &self.keybinds,
                    );
                    self.apply_settings_outcome(outcome);
                    return;
                }
                if !pressed && code.is_some_and(|c| self.swallowed_keys.remove(&c)) {
                    return;
                }
                // Active Settings inline property editor captures typing/Enter/Backspace/Esc before WM binds.
                if self.settings.is_editing_text() && !self.palette.is_open() {
                    if pressed {
                        if let Some(c) = code {
                            self.swallowed_keys.insert(c);
                        }
                        let outcome = self.settings.handle_key_event(
                            code,
                            &event.logical_key,
                            event.text.as_deref(),
                            true,
                            mods,
                            &self.live_config,
                            &self.keybinds,
                        );
                        self.apply_settings_outcome(outcome);
                    }
                    return;
                }
                if pressed && !self.palette.is_open() && !is_modifier_key_code(code) {
                    self.dismiss_transient_notice_on_user_action();
                }
                if pressed {
                    if code == Some(KeyCode::Escape) && self.kill_arm.is_active(Instant::now()) {
                        let _ = self.kill_arm.cancel();
                        self.swallowed_keys.insert(KeyCode::Escape);
                        self.screens.mark_redraw_all();
                        return;
                    }
                    if code == Some(KeyCode::Escape) && self.dock.is_dragging() {
                        self.swallowed_keys.insert(KeyCode::Escape);
                        if self.dock.cancel_drag_revert() {
                            self.sync_dock_layers_all();
                        }
                        self.set_output_cursor(output_id, CursorIcon::Default);
                        self.screens.mark_redraw_all();
                        return;
                    }
                    if code == Some(KeyCode::Escape) && self.drag.is_active() {
                        self.swallowed_keys.insert(KeyCode::Escape);
                        self.drag.cancel();
                        self.set_output_cursor(output_id, CursorIcon::Default);
                        self.screens.mark_redraw_all();
                        return;
                    }
                    if code == Some(KeyCode::Escape)
                        && !self.palette.is_open()
                        && self.settings.is_open()
                        && !mods.ctrl
                        && !mods.alt
                        && !mods.shift
                        && !mods.super_key
                    {
                        self.swallowed_keys.insert(KeyCode::Escape);
                        let outcome = self.settings.handle_key_event(
                            code,
                            &event.logical_key,
                            event.text.as_deref(),
                            true,
                            mods,
                            &self.live_config,
                            &self.keybinds,
                        );
                        self.apply_settings_outcome(outcome);
                        return;
                    }
                    if let Some(c) = code {
                        if let Some(cmd) = self.keybinds.lookup_command(c, mods) {
                            if event.repeat && matches!(cmd, HostKeyCommand::KillFocused) {
                                return;
                            }
                            self.swallowed_keys.insert(c);
                            // Release any modifiers/keys held in the Wayland seat before a WM chord
                            // runs so switching focus or opening the palette never latches Ctrl/Alt.
                            self.wayland.release_all_keys();
                            self.dispatch_host_key_command(event_loop, output_id, cmd);
                            return;
                        }
                    }
                    // Route typing, Backspace, Ctrl+F, Ctrl+U into Settings fuzzy search when
                    // Settings is open (after WM keybinds, before leaking to the focused terminal).
                    if !self.palette.is_open()
                        && self.settings.handles_search_key(
                            code,
                            &event.logical_key,
                            event.text.as_deref(),
                            mods,
                        )
                    {
                        if let Some(c) = code {
                            self.swallowed_keys.insert(c);
                        }
                        let outcome = self.settings.handle_key_event(
                            code,
                            &event.logical_key,
                            event.text.as_deref(),
                            true,
                            mods,
                            &self.live_config,
                            &self.keybinds,
                        );
                        self.apply_settings_outcome(outcome);
                        return;
                    }
                }

                let input = key_event_to_surface_input(&event, mods);
                if self.palette.is_open() {
                    if pressed {
                        if let Some(c) = code {
                            self.swallowed_keys.insert(c);
                        }
                        let outcome = self.palette.handle_key(&input);
                        self.apply_palette_outcome(event_loop, output_id, outcome);
                    }
                    return;
                }

                // Suppress OS key auto-repeats for keys whose initial press was swallowed by the
                // host (e.g. holding a trigger key past a modifier-release commit while recording)
                // so stray repeats never leak into the focused terminal or Wayland surface.
                if pressed && event.repeat && code.is_some_and(|c| self.swallowed_keys.contains(&c))
                {
                    return;
                }

                // Forward to focused surface provider.
                if let Some(win_id) = self.wm.seat.keyboard_focus {
                    if let Some(surface) = self.wm.windows.get(&win_id).map(|w| w.surface) {
                        self.route_surface_events(vec![(surface, input)]);
                        self.screens.mark_redraw(output_id);
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let Some(screen) = self.screens.get(output_id) else {
                    return;
                };
                let logical_pt = Vec2::new(
                    position.x as f32 / screen.scale_factor,
                    position.y as f32 / screen.scale_factor,
                );
                let viewport = screen.logical_size;
                let camera = screen.camera;
                self.cursor_pos.insert(window_id, logical_pt);
                self.pointer_output = Some(output_id);

                if self.palette.is_open() {
                    return;
                }

                let settings_on_output = self.active_overlay_output() == Some(output_id);
                // Active Settings header drag or pointer capture runs before other drags.
                if settings_on_output && self.settings.has_pointer_capture() {
                    let (consumed, cursor, redraw) =
                        self.settings.handle_mouse_move(logical_pt, viewport);
                    if consumed {
                        if let Some(leave) = self.pointer_router.clear_hover() {
                            self.route_surface_events(vec![leave]);
                        }
                        self.set_output_cursor(output_id, cursor);
                        if redraw {
                            self.screens.mark_redraw_all();
                        }
                        return;
                    }
                }

                if let Some((drag_out, prev_pt)) = self.alt_orbit_drag {
                    if drag_out == output_id {
                        let delta = logical_pt - prev_pt;
                        self.alt_orbit_drag = Some((output_id, logical_pt));
                        let entering_perspective =
                            self.wm.projection != CameraProjection::Perspective;
                        self.user_orbited_3d.insert(output_id);
                        if let Some(scr) = self.screens.get_mut(output_id) {
                            if entering_perspective
                                && scr.camera.projection == CameraProjection::Ortho
                            {
                                let vis_h = scr.logical_size.1 / scr.camera.zoom.max(0.08);
                                let d = perspective_ortho_equivalent_distance(
                                    vis_h,
                                    scr.target_camera.fov_y,
                                );
                                scr.camera.projection = CameraProjection::Perspective;
                                scr.camera.yaw = 0.0;
                                scr.camera.pitch = 0.0;
                                scr.camera.zoom = 1.0;
                                scr.camera.distance = d;
                                scr.target_camera.yaw = 0.0;
                                scr.target_camera.pitch = 0.0;
                                scr.target_camera.zoom = 1.0;
                                scr.target_camera.distance = d;
                            }
                            apply_alt_orbit_drag(&mut scr.target_camera, delta);
                            scr.needs_redraw = true;
                            scr.window.request_redraw();
                        }
                        if entering_perspective {
                            self.wm
                                .dispatch(WmAction::SetProjection(CameraProjection::Perspective));
                            self.drain_wm_effects();
                        }
                        return;
                    }
                }

                if self.dock.is_pointer_active() {
                    let ev = self.dock.on_mouse_move(output_id, logical_pt, viewport);
                    if ev.config_mutated {
                        self.sync_dock_layers_all();
                        self.mark_state_dirty();
                    }
                    if let Some(icon) = ev.cursor {
                        self.set_output_cursor(output_id, icon);
                    }
                    if ev.redraw || ev.config_mutated {
                        self.drain_wm_effects();
                        self.screens.mark_redraw_all();
                    }
                    return;
                }

                if self.drag.is_active() {
                    let ev = self
                        .drag
                        .on_mouse_move(output_id, logical_pt, viewport, &camera, &self.wm);
                    for action in ev.actions {
                        self.dispatch_wm_action(action);
                    }
                    self.drain_wm_effects();
                    self.set_output_cursor(output_id, ev.cursor.to_winit_cursor());
                    self.screens.mark_redraw_all();
                    return;
                }

                // Passive Settings hover runs after active drags so crossing the Settings window
                // during an active dock resize/move or window drag never stalls the drag.
                if settings_on_output && self.settings.is_open() {
                    let (consumed, cursor, redraw) =
                        self.settings.handle_mouse_move(logical_pt, viewport);
                    if consumed {
                        if let Some(leave) = self.pointer_router.clear_hover() {
                            self.route_surface_events(vec![leave]);
                        }
                        self.set_output_cursor(output_id, cursor);
                        if redraw {
                            self.screens.mark_redraw_all();
                        }
                        return;
                    }
                }

                let hud = self
                    .hud_hit_regions
                    .get(&output_id)
                    .cloned()
                    .unwrap_or_default();
                let popups = self.active_popup_hit_regions(output_id);
                let over_popup = hit_popup_region(
                    logical_pt,
                    viewport,
                    &camera,
                    &self.wm,
                    &popups,
                    self.theme.titlebar_height,
                )
                .is_some();
                let drag_cursor = if over_popup {
                    DragCursorHint::Default
                } else {
                    self.drag.hover_cursor(
                        output_id,
                        logical_pt,
                        viewport,
                        &camera,
                        &self.wm,
                        &hud,
                        &self.window_titlebars,
                        self.theme.titlebar_height,
                    )
                };
                let res = self.pointer_router.route_motion_with_popups(
                    output_id,
                    logical_pt,
                    viewport,
                    &camera,
                    &self.wm,
                    &hud,
                    &popups,
                    self.theme.titlebar_height,
                );
                let over_dock_hud = !over_popup
                    && self
                        .output_huds
                        .get(&output_id)
                        .is_some_and(|ids| res.owner == Some(HoverOwner::HudLayer(ids.dock)));
                let dock_cursor = if over_dock_hud {
                    self.dock_hit_region_for(output_id).and_then(|(rect, dl)| {
                        self.dock.hover_cursor(Some(rect), Some(&dl), logical_pt)
                    })
                } else {
                    None
                };
                if let Some(icon) = dock_cursor {
                    self.set_output_cursor(output_id, icon);
                } else if drag_cursor != DragCursorHint::Default {
                    self.set_output_cursor(output_id, drag_cursor.to_winit_cursor());
                } else if let Some(HoverOwner::WindowSurface(_, sid)) = res.owner {
                    let icon = match self.providers.get(&sid) {
                        Some(HostProvider::Wayland(w)) => self
                            .wayland_cursors
                            .get(&w.client_id())
                            .copied()
                            .unwrap_or(CursorIcon::Default),
                        _ => CursorIcon::Default,
                    };
                    self.set_output_cursor(output_id, icon);
                } else {
                    self.set_output_cursor(output_id, CursorIcon::Default);
                }
                if !res.surface_events.is_empty() {
                    self.route_surface_events(res.surface_events);
                    self.screens.mark_redraw(output_id);
                }
            }
            WindowEvent::CursorLeft { .. } => {
                self.alt_orbit_drag = None;
                if let Some(leave) = self.pointer_router.clear_hover() {
                    self.route_surface_events(vec![leave]);
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let pressed = state == ElementState::Pressed;
                let btn = mouse_button_from_winit(button);
                self.pointer_output = Some(output_id);
                if btn == glyph_port::MouseButton::Left {
                    self.left_mouse_down = pressed;
                }
                if pressed {
                    self.dismiss_transient_notice_on_user_action();
                }
                let logical_pt = self
                    .cursor_pos
                    .get(&window_id)
                    .copied()
                    .unwrap_or(Vec2::ZERO);

                if self.palette.is_open() {
                    if pressed {
                        self.dismiss_grabbing_popups_except(None);
                    }
                    if pressed && btn == glyph_port::MouseButton::Left {
                        let palette_layer = self.palette_layer;
                        let hit = self.hud_hit_regions.get(&output_id).and_then(|regions| {
                            regions
                                .iter()
                                .find(|r| r.layer_id == palette_layer)
                                .map(|r| {
                                    (
                                        r.rect.contains(logical_pt),
                                        r.draw_list
                                            .hit_test(
                                                logical_pt.x - r.rect.x,
                                                logical_pt.y - r.rect.y,
                                            )
                                            .map(str::to_owned),
                                    )
                                })
                        });
                        let outcome = match hit {
                            Some((true, Some(id))) if parse_palette_hit(&id).is_some() => {
                                self.palette.click_hit(&id)
                            }
                            Some((true, _)) | None => PaletteOutcome::Ignored,
                            // A click outside the rendered card dismisses the palette.
                            Some((false, _)) => {
                                self.palette.close();
                                PaletteOutcome::Closed
                            }
                        };
                        self.apply_palette_outcome(event_loop, output_id, outcome);
                    }
                    return;
                }

                // Clear ALL overlay/dock pointer captures on release BEFORE any press hit-testing,
                // so releasing a Settings/dock/PerfHud/template drag over another overlay never leaks capture.
                if !pressed && self.settings.handle_mouse_release(btn) {
                    self.set_output_cursor(output_id, CursorIcon::Default);
                    return;
                }
                if !pressed
                    && btn == glyph_port::MouseButton::Left
                    && (self.template_pointer_captured || self.perf_hud_pointer_captured)
                {
                    self.template_pointer_captured = false;
                    self.perf_hud_pointer_captured = false;
                    return;
                }
                if !pressed && self.dock.is_pointer_active() {
                    let ev = self.dock.on_mouse_release(btn);
                    if ev.consumed {
                        if let Some(icon) = ev.cursor {
                            self.set_output_cursor(output_id, icon);
                        }
                        if ev.redraw {
                            self.screens.mark_redraw_all();
                        }
                        return;
                    }
                }
                if pressed
                    && self.settings.is_open()
                    && self.active_overlay_output() == Some(output_id)
                {
                    if let Some(viewport) = self.screens.get(output_id).map(|s| s.logical_size) {
                        let mods = self.modifiers.modifiers();
                        let (consumed, outcome) = self.settings.handle_mouse_press(
                            logical_pt,
                            viewport,
                            btn,
                            mods,
                            &self.live_config,
                            &self.keybinds,
                            &self.theme,
                            self.config_path.as_deref(),
                        );
                        if consumed {
                            self.dismiss_grabbing_popups_except(None);
                            if let Some(leave) = self.pointer_router.clear_hover() {
                                self.route_surface_events(vec![leave]);
                            }
                            if self.settings.is_dragging() {
                                self.set_output_cursor(output_id, CursorIcon::Grabbing);
                            }
                            self.apply_settings_outcome(outcome);
                            return;
                        }
                        if outcome != SettingsOutcome::Ignored {
                            self.apply_settings_outcome(outcome);
                        }
                    }
                }
                // Test `template_draws` BEFORE `perf_hud_draws` to match top-to-bottom paint
                // stacking (`build_hud_for_output` appends live templates after `PerfHud`).
                if let Some(tpl_draws) = self.template_draws.get(&output_id) {
                    let hit = tpl_draws.iter().rev().find_map(|rt| {
                        let lx = logical_pt.x - rt.rect.x;
                        let ly = logical_pt.y - rt.rect.y;
                        if lx < 0.0 || ly < 0.0 || lx > rt.rect.width || ly > rt.rect.height {
                            return None;
                        }
                        rt.draw_list
                            .hit_test(lx, ly)
                            .map(|hid| (rt.id.clone(), hid.to_owned()))
                    });
                    if let Some((tpl_id, hit_id)) = hit {
                        if pressed && btn == glyph_port::MouseButton::Left {
                            self.template_pointer_captured = true;
                            if hit_id == format!("close_template:{tpl_id}")
                                || hit_id == "close_template"
                            {
                                self.remove_template_by_id(&tpl_id);
                                self.screens.mark_redraw_all();
                            }
                        }
                        return;
                    }
                }
                if self.debug_overlay.perf_hud {
                    if let Some(perf_dl) = self.perf_hud_draws.get(&output_id) {
                        let hit_id = perf_dl.hit_test(logical_pt.x, logical_pt.y);
                        let in_card = perf_dl.rects.first().is_some_and(|r| {
                            logical_pt.x >= r.rect[0]
                                && logical_pt.x <= r.rect[0] + r.rect[2]
                                && logical_pt.y >= r.rect[1]
                                && logical_pt.y <= r.rect[1] + r.rect[3]
                        });
                        if hit_id == Some("close_perf_hud") || in_card {
                            if pressed && btn == glyph_port::MouseButton::Left {
                                self.perf_hud_pointer_captured = true;
                                if hit_id == Some("close_perf_hud") {
                                    let mut next = self.debug_overlay;
                                    next.perf_hud = false;
                                    self.set_debug_overlay(next);
                                    // Keep capture latched until the matching release so an
                                    // orphan button-up never leaks to a window underneath.
                                    self.perf_hud_pointer_captured = true;
                                }
                            }
                            return;
                        }
                    }
                }

                if pressed {
                    let dock_viewport = self
                        .screens
                        .get(output_id)
                        .map_or((1600.0, 1000.0), |s| s.logical_size);
                    let dock_region = self.dock_hit_region_for(output_id);
                    let ev = self.dock.on_mouse_press(
                        output_id,
                        logical_pt,
                        dock_viewport,
                        dock_region.as_ref().map(|(r, _)| *r),
                        dock_region.as_ref().map(|(_, dl)| dl),
                        btn,
                    );
                    if ev.consumed {
                        self.dismiss_grabbing_popups_except(None);
                        if let Some(leave) = self.pointer_router.clear_hover() {
                            self.route_surface_events(vec![leave]);
                        }
                        self.apply_dock_actions(
                            event_loop,
                            output_id,
                            ev.actions,
                            ev.config_mutated,
                        );
                        if let Some(icon) = ev.cursor {
                            self.set_output_cursor(output_id, icon);
                        }
                        self.drain_wm_effects();
                        self.screens.mark_redraw_all();
                        return;
                    }
                }

                // Alt+left-drag orbits the 3D perspective stage camera.
                if btn == glyph_port::MouseButton::Left && self.modifiers.alt_key() {
                    if pressed {
                        self.alt_orbit_drag = Some((output_id, logical_pt));
                        return;
                    } else if self.alt_orbit_drag.take().is_some() {
                        return;
                    }
                } else if !pressed
                    && btn == glyph_port::MouseButton::Left
                    && self.alt_orbit_drag.take().is_some()
                {
                    return;
                }

                let Some(screen) = self.screens.get(output_id) else {
                    return;
                };
                let viewport = screen.logical_size;
                let camera = screen.camera;
                let hud = self
                    .hud_hit_regions
                    .get(&output_id)
                    .cloned()
                    .unwrap_or_default();
                let mods = self.modifiers.modifiers();

                let popups = self.active_popup_hit_regions(output_id);
                let over_popup = hit_popup_region(
                    logical_pt,
                    viewport,
                    &camera,
                    &self.wm,
                    &popups,
                    self.theme.titlebar_height,
                )
                .is_some();

                if pressed && !over_popup {
                    let ev = self.drag.on_mouse_press(
                        output_id,
                        logical_pt,
                        viewport,
                        &camera,
                        &self.wm,
                        &hud,
                        &self.window_titlebars,
                        self.theme.titlebar_height,
                        btn,
                        mods,
                        self.keybinds.wm_mod(),
                    );
                    if ev.consumed {
                        self.dismiss_grabbing_popups_except(None);
                        if let Some(leave) = self.pointer_router.clear_hover() {
                            self.route_surface_events(vec![leave]);
                        }
                        for action in ev.actions {
                            self.dispatch_wm_action(action);
                        }
                        self.drain_wm_effects();
                        self.set_output_cursor(output_id, ev.cursor.to_winit_cursor());
                        self.screens.mark_redraw_all();
                        return;
                    }
                } else if !pressed && self.drag.is_active() {
                    let ev = self
                        .drag
                        .on_mouse_release(output_id, logical_pt, viewport, &camera, &self.wm, btn);
                    if ev.consumed {
                        for action in ev.actions {
                            self.dispatch_wm_action(action);
                        }
                        self.drain_wm_effects();
                        self.set_output_cursor(output_id, ev.cursor.to_winit_cursor());
                        self.screens.mark_redraw_all();
                        return;
                    }
                }

                let res = self.pointer_router.route_button_with_popups(
                    output_id,
                    logical_pt,
                    viewport,
                    &camera,
                    &self.wm,
                    &hud,
                    &popups,
                    &self.window_titlebars,
                    self.theme.titlebar_height,
                    btn,
                    pressed,
                );
                if pressed {
                    // Dismiss any grabbing Wayland popup when the user clicks outside its surface
                    // (empty workspace, HUD, titlebar, or a different window).
                    let hit_surface = match self.pointer_router.hovered() {
                        Some(HoverOwner::WindowSurface(_, sid)) => Some(sid),
                        _ => None,
                    };
                    self.dismiss_grabbing_popups_except(hit_surface);
                }
                if let Some(win_id) = res.focus_window {
                    self.wm.dispatch(WmAction::FocusWindow(win_id));
                }
                if let Some(action) = res.wm_action {
                    self.dispatch_wm_action(action);
                }
                self.route_surface_events(res.surface_events);
                self.drain_wm_effects();
                self.screens.mark_redraw(output_id);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if self.palette.is_open() {
                    return;
                }
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x, y),
                    MouseScrollDelta::PixelDelta(p) => (p.x as f32 / 24.0, p.y as f32 / 24.0),
                };
                let logical_pt = self
                    .cursor_pos
                    .get(&window_id)
                    .copied()
                    .unwrap_or(Vec2::ZERO);

                if self.settings.is_open() && self.active_overlay_output() == Some(output_id) {
                    if let Some(viewport) = self.screens.get(output_id).map(|s| s.logical_size) {
                        let (consumed, redraw) = self.settings.handle_scroll(
                            logical_pt,
                            viewport,
                            dy,
                            &self.live_config,
                            &self.keybinds,
                        );
                        if consumed {
                            if redraw {
                                self.screens.mark_redraw(output_id);
                            }
                            return;
                        }
                    }
                }

                let dock_hit = self.dock_hit_region_for(output_id);
                let dock_rect = dock_hit.as_ref().map(|(r, _)| *r);
                let dock_dl = dock_hit.as_ref().map(|(_, dl)| dl);
                let (total_surfaces, max_visible) = self
                    .dock_surface_bounds
                    .get(&output_id)
                    .copied()
                    .unwrap_or((0, 0));
                let (total_hidden, max_hidden_visible) = self
                    .dock_hidden_bounds
                    .get(&output_id)
                    .copied()
                    .unwrap_or((0, 0));
                if self.dock.on_mouse_wheel_in_dock(
                    logical_pt,
                    dock_rect,
                    dock_dl,
                    dy,
                    total_surfaces,
                    max_visible,
                    total_hidden,
                    max_hidden_visible,
                ) {
                    self.screens.mark_redraw(output_id);
                    return;
                }

                // Alt+scroll zooms perspective distance smoothly.
                if self.modifiers.alt_key() {
                    if self.wm.projection == CameraProjection::Perspective {
                        self.user_orbited_3d.insert(output_id);
                        if self
                            .wm
                            .outputs
                            .get(&output_id)
                            .is_some_and(|o| o.overview && o.overview_fit_all)
                        {
                            self.wm.dispatch(WmAction::ToggleFitAllOverview);
                            self.drain_wm_effects();
                        }
                    }
                    if let Some(scr) = self.screens.get_mut(output_id) {
                        let factor = (1.0 - dy * 0.08).clamp(0.5, 1.5);
                        scr.target_camera.distance =
                            (scr.target_camera.distance * factor).clamp(150.0, 12_000.0);
                        scr.needs_redraw = true;
                        scr.window.request_redraw();
                    }
                    return;
                }

                let Some(screen) = self.screens.get(output_id) else {
                    return;
                };
                let viewport = screen.logical_size;
                let camera = screen.camera;
                let hud = self
                    .hud_hit_regions
                    .get(&output_id)
                    .cloned()
                    .unwrap_or_default();

                let popups = self.active_popup_hit_regions(output_id);
                if let Some(ev) = self.pointer_router.route_scroll_with_popups(
                    output_id,
                    logical_pt,
                    viewport,
                    &camera,
                    &self.wm,
                    &hud,
                    &popups,
                    self.theme.titlebar_height,
                    dx,
                    dy,
                ) {
                    self.route_surface_events(vec![ev]);
                    self.screens.mark_redraw(output_id);
                }
            }
            WindowEvent::RedrawRequested => {
                self.render_output(output_id);
            }
            _ => {}
        }
    }
}

/// Resolve a local agent badge for a window provider; remote terminals (`term.remote().is_some()`)
/// are never matched against local fleet agents by title.
fn local_terminal_badge(
    fleet: &FleetBridge,
    provider: Option<&HostProvider>,
    title: &str,
) -> Option<(String, [f32; 4])> {
    match provider {
        Some(HostProvider::Terminal(t)) if t.remote().is_none() => {
            fleet.badge_for_terminal(t.termd_id(), title)
        }
        _ => None,
    }
}

/// Build palette jump commands for local terminal windows matching local fleet agents, skipping
/// remote terminals so a remote window titled like a local agent cannot shadow it.
fn collect_local_agent_palette_jumps(
    wm: &WmState,
    providers: &HashMap<SurfaceId, HostProvider>,
    agents: &[crate::fleet_bridge::FleetAgent],
) -> Vec<PaletteCommand> {
    let mut agent_jumps: Vec<(String, PaletteCommand)> = Vec::new();
    let mut seen_agents: HashSet<(String, String)> = HashSet::new();
    for win in wm.windows.values() {
        let Some(HostProvider::Terminal(term)) = providers.get(&win.surface) else {
            continue;
        };
        if term.remote().is_some() {
            continue;
        }
        if let Some(agent) = match_terminal_to_agent(agents, term.termd_id(), &win.title) {
            if !seen_agents.insert((agent.host.clone(), agent.name.clone())) {
                continue;
            }
            let (pill, _) = status_pill(&agent.status);
            let safe_name = sanitize_badge_name(&agent.name);
            agent_jumps.push((
                safe_name.clone(),
                PaletteCommand {
                    label: format!("Agent: {safe_name} [{pill}]"),
                    shortcut: "jump".to_owned(),
                    command: HostKeyCommand::Wm(WmAction::FocusWindow(win.id)),
                },
            ));
        }
    }
    agent_jumps.sort_by(|a, b| a.0.cmp(&b.0));
    agent_jumps.into_iter().map(|(_, c)| c).collect()
}

fn resolve_split_cwd_from_candidates(
    live_pwd: Option<&str>,
    cached_cwd: Option<&str>,
    repo_dir: Option<&Path>,
) -> Option<String> {
    for raw in [live_pwd, cached_cwd].into_iter().flatten() {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && Path::new(trimmed).is_dir() {
            return Some(trimmed.to_owned());
        }
    }
    if let Some(dir) = repo_dir.filter(|p| p.is_dir()) {
        if let Some(s) = dir.to_str().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(s.to_owned());
        }
    }
    None
}

fn shorten_cwd_for_dock(cwd: &str, home: Option<&str>) -> String {
    let trimmed = cwd.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(h) = home
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty())
    {
        if trimmed == h {
            return "~".to_owned();
        }
        if let Some(rest) = trimmed.strip_prefix(h).and_then(|r| r.strip_prefix('/')) {
            return format!("~/{rest}");
        }
    }
    trimmed.to_owned()
}

fn collect_hidden_terminal_entries(
    cached: &[TermInfo],
    open_termd_ids: &HashSet<String>,
    fleet: &FleetBridge,
    kill_arm: &ArmedKillState,
    now: Instant,
    home: Option<&str>,
) -> Vec<DockHiddenTerminalEntry> {
    let mut entries: Vec<DockHiddenTerminalEntry> = cached
        .iter()
        .filter(|info| !open_termd_ids.contains(&info.id))
        .map(|info| {
            let title = if info.title.trim().is_empty() {
                info.id.clone()
            } else {
                info.title.trim().to_owned()
            };
            let status_badge = fleet.badge_for_terminal(Some(&info.id), &title);
            DockHiddenTerminalEntry {
                termd_id: info.id.clone(),
                title,
                subtitle: shorten_cwd_for_dock(&info.cwd, home),
                status_badge,
                kill_armed_progress: kill_arm.hidden_progress(&info.id, now),
            }
        })
        .collect();
    entries.sort_by(|a, b| a.termd_id.cmp(&b.termd_id));
    entries
}

/// Launch the `glyph-host` multi-output winit + wgpu event loop.
/// Outcome of [`save_config_unless_rejected`].
#[derive(Debug, PartialEq, Eq)]
enum ConfigSave {
    Saved,
    /// Not written; the message names the file and why it was rejected.
    Refused(String),
}

/// Write `cfg` to the config file at `path`, unless that file exists and was rejected when it was
/// last loaded (`rejected` holds why): Stage holds only part of what such a file says, so a save
/// would replace the user's settings with defaults. A missing file is created as usual.
fn save_config_unless_rejected(
    path: &Path,
    cfg: &StageLiveConfig,
    rejected: Option<&str>,
) -> Result<ConfigSave, String> {
    if let Some(why) = rejected {
        if std::fs::symlink_metadata(path).is_ok() {
            return Ok(ConfigSave::Refused(format!(
                "applied live, not saved: {} was rejected when loaded ({why}); fix the file to save again",
                path.display()
            )));
        }
    }
    save_live_config(path, cfg)?;
    Ok(ConfigSave::Saved)
}

pub fn run_stage_app(opts: StageOptions) -> Result<(), String> {
    let event_loop = EventLoop::<HostUserEvent>::with_user_event()
        .build()
        .map_err(|e| format!("failed creating winit event loop: {e}"))?;
    let proxy = event_loop.create_proxy();
    let mut app = StageApp::new(opts, proxy);
    event_loop
        .run_app(&mut app)
        .map_err(|e| format!("winit event loop error: {e}"))?;
    if let Some(err) = app.boot_error.take() {
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(tag: &str) -> Self {
            let seq = CAPTURE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("glyph-app-{tag}-{}-{seq}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("mkdir scratch");
            Self(dir)
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn default_live_config_path_uses_xdg_or_home_and_never_falls_back_to_tmp() {
        assert_eq!(
            resolve_default_live_config_path(
                Some(OsStr::new("/xdg")),
                Some(OsStr::new("/var/empty/stage-home"))
            ),
            Some(PathBuf::from("/xdg/glyph3d/stage.json"))
        );
        let from_home =
            resolve_default_live_config_path(None, Some(OsStr::new("/var/empty/stage-home")))
                .expect("home");
        assert!(from_home.ends_with("glyph3d/stage.json"));
        assert_eq!(resolve_default_live_config_path(None, None), None);
    }

    #[test]
    fn read_bounded_shader_file_and_capture_guards_reject_symlinks_fifos_and_oversize() {
        let dir = ScratchDir::new("guards");

        // 1. Valid shader read + oversize & non-UTF-8 rejection.
        let good = dir.0.join("ok.wgsl");
        std::fs::write(&good, "@vertex fn vs() {}\n").unwrap();
        assert_eq!(
            read_bounded_shader_file(&good).expect("read good wgsl"),
            "@vertex fn vs() {}\n"
        );
        let bad_utf8 = dir.0.join("bad.wgsl");
        std::fs::write(&bad_utf8, [0xffu8, 0xfe, 0xfd]).unwrap();
        assert!(read_bounded_shader_file(&bad_utf8).is_err());

        let huge = dir.0.join("huge.wgsl");
        std::fs::write(
            &huge,
            vec![b'a'; (crate::live_config::MAX_WATCHED_FILE_BYTES + 8) as usize],
        )
        .unwrap();
        assert!(read_bounded_shader_file(&huge).is_err());

        // 2. Atomic PNG write creates valid 0o600 PNG with no leftover temp files.
        let png_path = dir.0.join("shots").join("out.png");
        let rgba = vec![
            255u8, 0, 128, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        let written = write_png_atomic(&png_path, 2, 2, rgba.clone()).expect("write png");
        assert!(written > 8);
        let raw = std::fs::read(&png_path).expect("read png");
        assert_eq!(&raw[..8], b"\x89PNG\r\n\x1a\n");

        // Reject empty path and existing directory target.
        assert!(verify_capture_target_path(Path::new("")).is_err());
        assert!(verify_capture_target_path(&dir.0.join("shots")).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mode = std::fs::symlink_metadata(&png_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);

            // FIFO must be rejected immediately without blocking.
            let fifo = dir.0.join("shader.fifo");
            let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
            // SAFETY: valid nul-terminated C path pointer for `mkfifo`.
            assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
            assert!(read_bounded_shader_file(&fifo).is_err());

            // Symlink leaf and user-owned symlinked parent dir must be rejected.
            let target = dir.0.join("untouched.png");
            std::fs::write(&target, b"KEEP").unwrap();
            let leaf_link = dir.0.join("link.png");
            std::os::unix::fs::symlink(&target, &leaf_link).unwrap();
            assert!(write_png_atomic(&leaf_link, 2, 2, rgba.clone()).is_err());
            assert_eq!(std::fs::read(&target).unwrap(), b"KEEP");

            let real_dir = dir.0.join("real-cap");
            let nested = real_dir.join("sub");
            std::fs::create_dir_all(&nested).unwrap();
            let dir_link = dir.0.join("link-cap");
            std::os::unix::fs::symlink(&real_dir, &dir_link).unwrap();
            assert!(verify_capture_target_path(&dir_link.join("a.png")).is_err());

            // World-writable symlinked ancestor rejected; private 0o700 euid-owned ancestor allowed.
            std::fs::set_permissions(&real_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
            assert!(verify_capture_target_path(&dir_link.join("sub").join("a.png")).is_err());
            std::fs::set_permissions(&real_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            write_png_atomic(&dir_link.join("sub").join("a.png"), 2, 2, rgba)
                .expect("private euid-owned symlinked ancestor should succeed");
            assert!(nested.join("a.png").is_file());

            // Root sticky `/tmp` must be accepted for atomic capture output (`stagectl shot /tmp/out.png`).
            let tmp_shot = std::env::temp_dir()
                .join(format!("glyph-stage-shot-check-{}.png", std::process::id()));
            verify_capture_target_path(&tmp_shot)
                .expect("stagectl shot /tmp/<file>.png must succeed");
        }
    }

    #[test]
    fn remote_terminal_with_matching_title_receives_no_local_agent_badge_or_palette_jump() {
        use crate::fleet_bridge::{AgentStatus, FleetAgent};
        use crate::providers::terminal::{parse_remote_tty_target, TerminalProvider};

        let local_agent = FleetAgent {
            name: "lead".to_owned(),
            host: "node-1".to_owned(),
            status: AgentStatus::Processing,
            session: "agent-lead".to_owned(),
            backend: "claude".to_owned(),
        };
        let fleet = FleetBridge::from_static(vec![local_agent.clone()]);

        let remote_surface = SurfaceId(900);
        let remote_target = parse_remote_tty_target("peer-box/agents/agent-lead").unwrap();
        let remote_term =
            TerminalProvider::offline_demo(remote_surface, "lead", "agents", 80, 24, (9.0, 18.0))
                .with_remote(remote_target);
        assert!(remote_term.remote().is_some());
        assert_eq!(remote_term.termd_id(), None);

        let local_surface = SurfaceId(901);
        let local_term =
            TerminalProvider::offline_demo(local_surface, "lead", "agents", 80, 24, (9.0, 18.0));

        let mut providers = HashMap::new();
        providers.insert(
            remote_surface,
            HostProvider::Terminal(Box::new(remote_term)),
        );
        providers.insert(local_surface, HostProvider::Terminal(Box::new(local_term)));

        // Remote window titled "lead" gets NO local badge; local window titled "lead" DOES.
        assert_eq!(
            local_terminal_badge(&fleet, providers.get(&remote_surface), "lead"),
            None
        );
        assert!(local_terminal_badge(&fleet, providers.get(&local_surface), "lead").is_some());

        // Palette jump must point to the local window, never the remote window (even if remote
        // appears first).
        let mut wm = WmState::new();
        let (_out, _ws) = wm.add_output("o", (1600.0, 1000.0), 1.0);
        let remote_win = wm
            .open_window(WindowSpec::new(remote_surface, "lead", "glyph.terminal"))
            .expect("open remote win");
        let local_win = wm
            .open_window(WindowSpec::new(local_surface, "lead", "glyph.terminal"))
            .expect("open local win");
        let jumps = collect_local_agent_palette_jumps(&wm, &providers, &[local_agent]);
        assert_eq!(jumps.len(), 1);
        assert_eq!(
            jumps[0].command,
            HostKeyCommand::Wm(WmAction::FocusWindow(local_win)),
            "palette jump must target local window {local_win:?}, not remote {remote_win:?}"
        );
    }

    #[test]
    fn dynamic_probe_label_does_not_self_loop_redraws() {
        let theme = ThemeTokens::dark();
        let rule: ProbeRule = serde_json::from_value(serde_json::json!({
            "id": "frame-counter",
            "expr": "total_frames > 0",
            "label": "frames {{total_frames}}",
            "severity": "info"
        }))
        .unwrap();
        let compiled = rule.compile().unwrap();
        let mut probes = BTreeMap::new();
        probes.insert(
            "frame-counter".to_owned(),
            RegisteredProbe {
                compiled,
                active: false,
                label: String::new(),
                color: theme.accent.0,
                trigger_count: 0,
                last_error: None,
            },
        );

        // Frame 1: inactive -> active requests exactly 1 follow-up redraw and emits 1 event.
        let (ev1, redraw1) = evaluate_probe_map(
            &mut probes,
            &serde_json::json!({ "total_frames": 1 }),
            &theme,
        );
        assert!(redraw1);
        assert_eq!(ev1.len(), 1);
        assert_eq!(probes["frame-counter"].label, "frames 1");
        assert_eq!(probes["frame-counter"].trigger_count, 1);

        // Frame 2 & 3: label changes every frame, but active state is unchanged -> NO redraw loop.
        let (ev2, redraw2) = evaluate_probe_map(
            &mut probes,
            &serde_json::json!({ "total_frames": 2 }),
            &theme,
        );
        assert!(
            !redraw2,
            "dynamic label update on an already-active probe must not request a redraw"
        );
        assert!(ev2.is_empty());
        assert_eq!(probes["frame-counter"].label, "frames 2");
        assert_eq!(probes["frame-counter"].trigger_count, 1);

        let (ev3, redraw3) = evaluate_probe_map(
            &mut probes,
            &serde_json::json!({ "total_frames": 3 }),
            &theme,
        );
        assert!(!redraw3);
        assert!(ev3.is_empty());
        assert_eq!(probes["frame-counter"].label, "frames 3");

        // Returning to inactive emits the clearing event and requests 1 redraw to clear the pill.
        let (ev4, redraw4) = evaluate_probe_map(
            &mut probes,
            &serde_json::json!({ "total_frames": 0 }),
            &theme,
        );
        assert!(redraw4);
        assert_eq!(ev4.len(), 1);
        assert!(!probes["frame-counter"].active);
    }

    #[test]
    fn parity_probe_flipping_every_frame_is_bounded_to_one_probe_redraw() {
        let theme = ThemeTokens::dark();
        let rule: ProbeRule = serde_json::from_value(serde_json::json!({
            "id": "parity",
            "expr": "round(total_frames / 2) * 2 == total_frames",
            "label": "even {{total_frames}}",
            "severity": "info"
        }))
        .unwrap();
        let mut probes = BTreeMap::new();
        probes.insert(
            "parity".to_owned(),
            RegisteredProbe {
                compiled: rule.compile().unwrap(),
                active: false,
                label: String::new(),
                color: theme.accent.0,
                trigger_count: 0,
                last_error: None,
            },
        );
        let out_a = OutputId(1);
        let out_b = OutputId(2);
        let all = [out_a, out_b];
        let mut probe_redraw_pending = HashSet::new();

        // One external cause produces frame 2 on output A (active false -> true): schedules 1
        // follow-up redraw on all outputs (both A and B marked pending).
        let (_, flip1) = evaluate_probe_map(
            &mut probes,
            &serde_json::json!({ "total_frames": 2 }),
            &theme,
        );
        assert!(flip1);
        assert!(consume_probe_redraw_gate(
            out_a,
            flip1,
            all,
            &mut probe_redraw_pending
        ));
        assert!(probe_redraw_pending.contains(&out_a));
        assert!(probe_redraw_pending.contains(&out_b));

        // Output B renders its probe-caused follow-up first (frame 3, active true -> false):
        // must consume ONLY B's entry and NOT schedule another redraw or clear A's flag.
        let (_, flip2) = evaluate_probe_map(
            &mut probes,
            &serde_json::json!({ "total_frames": 3 }),
            &theme,
        );
        assert!(flip2);
        assert!(
            !consume_probe_redraw_gate(out_b, flip2, all, &mut probe_redraw_pending),
            "output B probe-caused frame must not schedule another redraw"
        );
        assert!(
            probe_redraw_pending.contains(&out_a),
            "output B rendering must not clear output A's probe_redraw_pending flag"
        );

        // Output A now renders its probe-caused follow-up (frame 4, active false -> true):
        // A's own flag is still set, so the gate returns false and the multi-output loop halts.
        let (_, flip3) = evaluate_probe_map(
            &mut probes,
            &serde_json::json!({ "total_frames": 4 }),
            &theme,
        );
        assert!(flip3);
        assert!(
            !consume_probe_redraw_gate(out_a, flip3, all, &mut probe_redraw_pending),
            "output A probe-caused frame must never schedule another probe-caused frame"
        );
        assert!(probe_redraw_pending.is_empty());
    }

    #[test]
    fn repo_error_notice_label_classifies_common_failures() {
        assert_eq!(
            repo_error_notice_label("refusing to open home directory '/tmp/h' as a 3D repo"),
            "REPO ERR: home dir"
        );
        assert_eq!(
            repo_error_notice_label("refusing to open filesystem root '/' as a 3D repo"),
            "REPO ERR: root dir"
        );
        assert_eq!(
            repo_error_notice_label(
                "repo '/tmp/big' exceeds Stage preflight limit (>50000 source files)"
            ),
            "REPO ERR: too large"
        );
        assert_eq!(
            repo_error_notice_label("[hyper] Refused: host blocks need 157 GiB"),
            "REPO ERR: too large"
        );
        assert_eq!(
            repo_error_notice_label("repo scene path is not a directory: /nope"),
            "REPO ERR: bad path"
        );
        assert_eq!(
            repo_error_notice_label("missing or unreadable baked atlas asset curves.bin"),
            "REPO ERR: no atlas"
        );
        assert_eq!(repo_error_notice_label("unexpected failure"), "REPO ERR");
        assert!(is_modifier_key_code(Some(KeyCode::SuperLeft)));
        assert!(!is_modifier_key_code(Some(KeyCode::KeyB)));

        let exited = ExitedApp {
            pid: 9999,
            name: "vscodium".to_owned(),
            argv: vec!["vscodium-electron".to_owned()],
            exit_code: Some(1),
            signal: None,
            elapsed_ms: 420,
            terminated_by_host: false,
            stderr_tail: Some("line 1\nMissing X server or $DISPLAY\n".to_owned()),
            log_path: Some(PathBuf::from("/tmp/apps/vscodium.log")),
        };
        assert!(exited.is_unexpected_failure());
        let detail = format_exited_app_detail(&exited);
        assert!(detail.contains("pid=9999"), "{detail}");
        assert!(detail.contains("elapsed=420ms"), "{detail}");
        assert!(detail.contains("log=/tmp/apps/vscodium.log"), "{detail}");
        assert!(detail.contains("Missing X server or $DISPLAY"), "{detail}");
    }

    #[test]
    fn shorten_cwd_and_collect_hidden_terminal_entries_filter_open_and_carry_kill_arm() {
        assert_eq!(
            shorten_cwd_for_dock("/var/example-user", Some("/var/example-user")),
            "~"
        );
        assert_eq!(
            shorten_cwd_for_dock("/var/example-user/dev/glyph", Some("/var/example-user/")),
            "~/dev/glyph"
        );
        assert_eq!(
            shorten_cwd_for_dock("/var/example-user2/x", Some("/var/example-user")),
            "/var/example-user2/x"
        );
        assert_eq!(shorten_cwd_for_dock("  ", Some("/var/example-user")), "");

        let mk_info = |id: &str, title: &str, cwd: &str| TermInfo {
            id: id.to_owned(),
            handle: 0,
            pid: 123,
            argv: vec!["zsh".to_owned()],
            cwd: cwd.to_owned(),
            cols: 80,
            rows: 24,
            title: title.to_owned(),
            alt: false,
            seq: 0,
            created_at: 0,
            subscribers: Default::default(),
            owner: None,
        };
        let cached = vec![
            mk_info("t-open", "editor", "/var/example-user/dev"),
            mk_info("t-hid-b", "", "/var/example-user/dev/repo"),
            mk_info("t-hid-a", "worker", "/var/example-user"),
        ];
        let open: HashSet<String> = ["t-open".to_owned()].into_iter().collect();
        let fleet = FleetBridge::disabled();
        let mut arm = ArmedKillState::new();
        let t0 = Instant::now();
        arm.trigger(ArmedKillTarget::HiddenTerminal("t-hid-b".to_owned()), t0);

        let hidden = collect_hidden_terminal_entries(
            &cached,
            &open,
            &fleet,
            &arm,
            t0 + Duration::from_millis(750),
            Some("/var/example-user"),
        );
        assert_eq!(hidden.len(), 2);
        assert_eq!(hidden[0].termd_id, "t-hid-a");
        assert_eq!(hidden[0].title, "worker");
        assert_eq!(hidden[0].subtitle, "~");
        assert_eq!(hidden[0].kill_armed_progress, 0.0);

        assert_eq!(hidden[1].termd_id, "t-hid-b");
        assert_eq!(hidden[1].title, "t-hid-b");
        assert_eq!(hidden[1].subtitle, "~/dev/repo");
        assert!((hidden[1].kill_armed_progress - 0.75).abs() < 1e-3);
    }

    #[test]
    fn resolve_split_cwd_prefers_live_pwd_then_cached_then_repo_and_rejects_missing() {
        let dir_live = ScratchDir::new("split-cwd-live");
        let dir_cached = ScratchDir::new("split-cwd-cached");
        let dir_repo = ScratchDir::new("split-cwd-repo");
        let missing = dir_live.0.join("does-not-exist");

        // 1. Live OSC-7 pwd wins over cached TermInfo::cwd.
        let got = resolve_split_cwd_from_candidates(
            Some(dir_live.0.to_str().unwrap()),
            Some(dir_cached.0.to_str().unwrap()),
            Some(&dir_repo.0),
        );
        assert_eq!(got.as_deref(), dir_live.0.to_str());

        // 2. Missing/blank live pwd falls back cleanly to cached cwd.
        let got = resolve_split_cwd_from_candidates(
            Some(missing.to_str().unwrap()),
            Some(dir_cached.0.to_str().unwrap()),
            Some(&dir_repo.0),
        );
        assert_eq!(got.as_deref(), dir_cached.0.to_str());

        // 3. Repo directory works when focused surface is a 3D Repo.
        let got = resolve_split_cwd_from_candidates(Some("   "), None, Some(&dir_repo.0));
        assert_eq!(got.as_deref(), dir_repo.0.to_str());

        // 4. All missing -> None (g3d-termd uses default login shell CWD).
        let got = resolve_split_cwd_from_candidates(
            Some(missing.to_str().unwrap()),
            Some(missing.to_str().unwrap()),
            Some(&missing),
        );
        assert_eq!(got, None);
    }
}

#[cfg(test)]
mod config_save_tests {
    use super::*;

    /// A stage.json Stage rejected (here: one unknown key beside a custom setting) is never
    /// overwritten by a persisted edit; once the file loads cleanly, saving works again, and a
    /// missing file is created.
    #[test]
    fn a_rejected_config_file_is_never_saved_over() {
        let dir = std::env::temp_dir().join(format!("glyph-cfgsave-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .expect("chmod 0700");
        }
        let path = dir.join("stage.json");
        let bad = r#"{"theme": {"font_px": 17.0, "no_such_token": 1.0}}"#;
        std::fs::write(&path, bad).expect("write rejected config");
        let rejected = StageLiveConfig::from_json_str(bad).expect_err("unknown key is rejected");
        assert!(rejected.contains("no_such_token"), "{rejected}");

        let mut edit = StageLiveConfig::default();
        edit.theme.font_px = 15.0;
        match save_config_unless_rejected(&path, &edit, Some(&rejected)).expect("no I/O error") {
            ConfigSave::Refused(why) => {
                assert!(why.contains(&path.display().to_string()), "{why}");
                assert!(why.contains("no_such_token"), "{why}");
            }
            ConfigSave::Saved => panic!("saved over a rejected config file"),
        }
        assert_eq!(std::fs::read_to_string(&path).expect("read"), bad);

        let fixed = r#"{"theme": {"font_px": 17.0}}"#;
        std::fs::write(&path, fixed).expect("fix config");
        let rejected = StageLiveConfig::from_json_str(fixed).err();
        assert_eq!(rejected, None);
        assert_eq!(
            save_config_unless_rejected(&path, &edit, rejected.as_deref()),
            Ok(ConfigSave::Saved)
        );
        let saved = StageLiveConfig::from_json_str(&std::fs::read_to_string(&path).expect("read"))
            .expect("saved config loads");
        assert_eq!(saved.theme.font_px, 15.0);

        std::fs::remove_file(&path).expect("remove config");
        assert_eq!(
            save_config_unless_rejected(&path, &edit, Some("stale reason")),
            Ok(ConfigSave::Saved)
        );
        assert!(path.is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
