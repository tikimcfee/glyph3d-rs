//! `winit::application::ApplicationHandler` driving `WmState`, live `TerminalProvider`s,
//! live 3D `Scene3DProvider`s, nested Wayland / SHM `FrameRing` / remote pixel surfaces,
//! native `glyph-ui` HUD layer surfaces and command palette, Unix-socket `ControlPort`,
//! smooth camera/strip interpolation, and multi-output `StageCompositor::render`.

mod boot;
mod config;
mod control;
mod frame;
mod hud;
mod input;
mod inspect;
mod plugins;
mod remote_stream;
mod render;
mod templates;
mod terminals;
mod wayland;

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
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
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

use self::config::default_live_config_path;
use self::hud::OutputHudIds;
use self::templates::{
    consume_probe_redraw_gate, RegisteredProbe, RenderedTemplate, MAX_LIVE_PROBES,
    MAX_LIVE_TEMPLATES,
};
use self::terminals::{collect_local_agent_palette_jumps, local_terminal_badge};

/// User events waking the `winit` event loop from background threads (zero polling).
#[derive(Debug)]
pub enum HostUserEvent {
    Wake,
}

/// Top-level `glyph-host` multi-output compositor application.
pub struct StageApp {
    opts: StageOptions,
    /// Wakes the event loop from another thread (`HostUserEvent::Wake` in `run_stage_app`).
    wake: Arc<dyn Fn() + Send + Sync>,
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
    /// config must not replace that file (see [`save_config_unless_rejected`](config::save_config_unless_rejected)).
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
    pub fn new(opts: StageOptions, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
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
            wake,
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
        Arc::clone(&self.wake)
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
        self.handle_window_event(event_loop, window_id, event);
    }
}

pub fn run_stage_app(opts: StageOptions) -> Result<(), String> {
    let event_loop = EventLoop::<HostUserEvent>::with_user_event()
        .build()
        .map_err(|e| format!("failed creating winit event loop: {e}"))?;
    let proxy = event_loop.create_proxy();
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let _ = proxy.send_event(HostUserEvent::Wake);
    });
    let mut app = StageApp::new(opts, wake);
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
    use super::render::CAPTURE_TMP_SEQ;

    use super::*;

    pub(super) struct ScratchDir(pub(super) PathBuf);

    impl ScratchDir {
        pub(super) fn new(tag: &str) -> Self {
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
}
