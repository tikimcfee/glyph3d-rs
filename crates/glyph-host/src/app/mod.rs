//! `winit::application::ApplicationHandler` driving `WmState`, live `TerminalProvider`s,
//! live 3D `Scene3DProvider`s, nested Wayland / SHM `FrameRing` / remote pixel surfaces,
//! native `glyph-ui` HUD layer surfaces and command palette, Unix-socket `ControlPort`,
//! smooth camera/strip interpolation, and multi-output `StageCompositor::render`.

mod boot;
mod capture;
mod config;
mod context;
mod control;
mod elements;
mod frame;
#[cfg(test)]
mod frame_pace_tests;
mod hud;
mod input;
mod inspect;
mod links;
#[cfg(test)]
mod media_tests;
#[cfg(test)]
mod multi_output_tests;
mod output;
mod plugins;
mod remote_stream;
#[cfg(test)]
mod remote_tile_tests;
mod render;
#[cfg(test)]
mod smooth_resize_tests;
mod templates;
mod terminals;
mod wayland;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use glam::Vec2;
use glyph_compose::StageCompositor;
use glyph_gpu::gpu::GpuContext;
use glyph_port::{
    CompositorMessage, DebugOverlayFlags, ShaderSource, StageShaderKind, SurfaceMessage, WmEvent,
};
use glyph_ui::{
    build_dock_collapsed_tab, build_dock_sidebar_with_bounds, DockHiddenTerminalEntry,
    DockSidebarModel, EmptyViewportCueModel, MinimapModel, UiDrawList, UiTemplate,
};
use glyph_wm::{
    CameraProjection, KeyboardInteractivity, LayerAnchor, LayerSurfaceId, LayerZ, OutputId, Rect2D,
    SplitPlacement, SurfaceId, WindowId, WindowSpec, WmAction, WmEffect, WmState, WorkspaceId,
};
use term_session::{Snapshot, TermInfo, TerminalDirectory, Ticket};
use winit::application::ApplicationHandler;
use winit::event::{DeviceEvent, DeviceId, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::KeyCode;
use winit::window::{CursorIcon, WindowId as WinitWindowId};

use crate::anim::WindowAnimator;
use crate::camera_framing::{
    compute_fit_all_ortho, compute_fit_all_perspective, compute_ortho_camera,
    compute_perspective_landing, compute_perspective_target, perspective_ortho_equivalent_distance,
};
use crate::clipboard::HostClipboard;
use crate::context_menu::ContextMenu;
use crate::control_server::ControlServer;
use crate::dock::{
    collect_dock_surfaces, dock_layer_layout, provider_kind_badge,
    sync_output_dock_and_minimap_layers, DockAction, DockController,
};
use crate::drag::DragController;
use crate::fleet_bridge::{match_terminal_to_agent, status_pill, FleetBridge};
use crate::fleet_spawn::PendingAgentSpawn;
use crate::guide::GuideWindow;
use crate::input::{HostKeyCommand, HoverOwner, ModifierTracker, PointerRouter, PopupHitRegion};
use crate::keybinds::{KeybindAction, KeybindRegistry};
use crate::kill_arm::{ArmedBy, ArmedKillState, ArmedKillTarget, KillArmOutcome};
use crate::launcher::{parse_command_line, AppLauncher, ExitedApp, TrackedAppInfo};
use crate::links::{open_url_locally, RemoteFileFetcher, RemoteLoopbackBridge, SshLoopbackBridge};
use crate::live_config::{
    format_dock_patch_bytes, format_live_config_bytes, read_bounded_regular_file,
    write_private_config_bytes, ShaderFileChange, StageLiveConfig, StageWatchers,
};
use crate::metrics::{StageDiagnostics, StageMetrics};
use crate::palette::{
    running_app_command, CommandPalette, LiveTargetKind, PaletteCommand, PaletteDynamicEntry,
    PaletteOutcome,
};
use crate::plugin::{PluginConfig, PluginFileWatcher, UiPluginHost};
use crate::providers::frame_ring::{resolve_surface_socket, RingRoute};
use crate::providers::terminal::{
    parse_remote_tty_target, resolve_bus_stream_socket, stage_terminal_env, TerminalProvider,
    TerminalSpawner,
};
use crate::providers::wayland::{wayland_cursor_shape_to_winit, WaylandRoute};
use crate::providers::{
    ExternalRingProvider, FrameRingManager, HostProvider, Scene3DProvider, WaylandManager,
    WaylandSurfaceProvider,
};
use crate::screens::{default_camera_for_viewport, ScreenSet};
use crate::settings::{SettingsOutcome, SettingsWindow};
use crate::spawn_modal::SpawnModalWindow;
#[cfg(test)]
use crate::state_store::match_restored_windows;
use crate::state_store::{
    load_stage_state_detailed, match_restored_windows_with_chats, quarantine_corrupt_state,
    resolve_state_path, save_stage_state, LoadStateError, StageStateFile, StateAutosave,
    WindowBinding, WindowBindingKind,
};
use crate::viewer::FileViewerWindow;
use crate::{StageModKey, StageOptions};

use self::config::resolve_stage_paths_from_env;
use self::templates::RegisteredProbe;
use self::terminals::{
    collect_hidden_terminal_palette_jumps, collect_open_pane_palette_jumps,
    collect_workspace_palette_jumps,
};

/// User events waking the `winit` event loop from background threads or display VSync callbacks
/// (zero polling).
#[derive(Debug)]
pub enum HostUserEvent {
    Wake,
    /// SIGTERM, SIGINT or SIGHUP arrived: save and exit.
    Exit,
    /// Per-output hardware VSync tick (macOS 14+ `CADisplayLink`).
    #[cfg_attr(
        not(target_os = "macos"),
        expect(
            dead_code,
            reason = "constructed by macOS CADisplayLink callback and cross-platform VSync tests"
        )
    )]
    Vsync {
        output_id: OutputId,
        timestamp: f64,
        duration: f64,
    },
    /// macOS `CapsLock` toggle observed by the zero-permission local `FlagsChanged` monitor
    /// (since `winit 0.30.13` drops `CapsLock` inside `WinitView::update_modifiers`).
    #[cfg_attr(
        not(target_os = "macos"),
        expect(
            dead_code,
            reason = "constructed by macOS local FlagsChanged monitor and cross-platform tests"
        )
    )]
    MacosCapsLock,
    /// System-intercepted key swallowed and forwarded by the opt-in macOS `CGEventTap`.
    #[cfg_attr(
        not(target_os = "macos"),
        expect(
            dead_code,
            reason = "constructed by macOS CGEventTap callback and cross-platform tests"
        )
    )]
    MacosTapKey(crate::macos_capture::TapKeyEvent),
    /// Release chord matched inside the macOS `CGEventTap` callback (tap already disabled in
    /// callback; Stage ends capture and swallows trailing repeat/release for `code`).
    #[cfg_attr(
        not(target_os = "macos"),
        expect(
            dead_code,
            reason = "constructed by macOS CGEventTap callback and cross-platform tests"
        )
    )]
    MacosTapReleaseCapture {
        code: KeyCode,
    },
    /// macOS disabled the active `CGEventTap` (`kCGEventTapDisabledByTimeout` /
    /// `kCGEventTapDisabledByUserInput`); Stage ends capture and notifies the user.
    #[cfg_attr(
        not(target_os = "macos"),
        expect(
            dead_code,
            reason = "constructed by macOS CGEventTap callback and cross-platform tests"
        )
    )]
    MacosTapDisabledByTimeout,
}

/// Destination for an asynchronous host clipboard read queued by [`HostClipboard::request_read_target`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PasteTarget {
    Palette,
    SpawnModal,
    ViewerSearch,
    GuideSearch,
    SettingsText,
    Surface(SurfaceId),
}

/// Persistence key in [`StageStateFile::pane_font_sizes`] for the File Viewer modal.
pub(super) const VIEWER_ZOOM_KEY: &str = "viewer";
/// Persistence key in [`StageStateFile::pane_font_sizes`] for the User Guide window.
pub(super) const GUIDE_ZOOM_KEY: &str = "guide";

/// Which output owns each single-instance floating modal/overlay while it is open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ModalOutputs {
    pub(super) palette: Option<OutputId>,
    pub(super) settings: Option<OutputId>,
    pub(super) guide: Option<OutputId>,
    pub(super) viewer: Option<OutputId>,
    pub(super) spawn_modal: Option<OutputId>,
}

/// Top-level `glyph-host` multi-output compositor application.
pub struct StageApp {
    opts: StageOptions,
    /// Wakes the event loop from another thread (`HostUserEvent::Wake` in `run_stage_app`).
    wake: Arc<dyn Fn() + Send + Sync>,
    gpu: Option<GpuContext>,
    /// Shared unified glyph-field pipeline cache & `@group(1)` glyph + sparse colour-emoji atlas
    /// united across `StageCompositor` and every `Scene3DProvider`.
    shared_pipelines: Option<Arc<Mutex<glyph_field_derived::DerivedPipelines>>>,
    shared_atlas: Option<Arc<Mutex<glyph_gpu::SharedGlyphAtlas>>>,
    compositor: Option<StageCompositor>,
    // Declared before `screens` so any Wayland clipboard drops before its display window.
    clipboard: Option<HostClipboard>,
    pending_paste_reqs: HashMap<u64, PasteTarget>,
    next_clipboard_req_id: u64,
    screens: ScreenSet,
    wm: WmState,
    animator: WindowAnimator,
    closing_ghosts: crate::closing_ghost::ClosingGhostSet,
    drag: DragController,
    /// Seed group folds for newly opened outputs (mirrored from primary output).
    default_dock_folds: BTreeMap<String, bool>,
    /// Seed collapsed machine sections for newly opened outputs (mirrored from primary output).
    default_dock_machine_folds: BTreeSet<String>,
    kill_arm: ArmedKillState,
    autosave: StateAutosave,
    state_path: PathBuf,
    /// Per-pane saved font-size overrides (logical px), persisted in `state.json` under
    /// `pane_font_sizes`. Keyed by `"term:<group>/<termd_id>"`, `"viewer"`, or `"guide"`.
    pane_font_sizes: BTreeMap<String, f32>,
    config_path: Option<PathBuf>,
    /// Optional base `stage.json` used to seed an isolated instance's config once on first boot.
    isolated_config_seed: Option<PathBuf>,
    live_config: StageLiveConfig,
    config_gen: u64,
    shader_gen: u64,
    shader_errors: BTreeMap<StageShaderKind, String>,
    /// Outcome of the last `stage.json` read or save (clean, skipped unknown keys, or hard error).
    config_status: config::ConfigStatus,
    /// stage.json's bytes as Stage last loaded or wrote them; a save replaces only those
    /// ([`save_config_if_unchanged`](config::save_config_if_unchanged)).
    config_read: Option<Vec<u8>>,
    watchers: StageWatchers,
    ui_plugins: UiPluginHost,
    plugin_watcher: Option<PluginFileWatcher>,
    templates: BTreeMap<String, (LayerSurfaceId, UiTemplate)>,
    template_pointer_captured: bool,
    probes: BTreeMap<String, RegisteredProbe>,
    debug_overlay: DebugOverlayFlags,
    env_profile_enabled: bool,
    terms: terminals::StageTerminals,
    providers: HashMap<SurfaceId, HostProvider>,
    /// Profile 3A authoritative 3D state bridges paired with local `Scene3DProvider` surfaces.
    remote_scenes: HashMap<SurfaceId, crate::remote_scene::RemoteSceneBridge>,
    /// Per-host `stage.desk.rt/v1` 2.5 ms Opus audio receivers (one per active remote `desk://` host).
    desk_audio: HashMap<String, crate::media::DeskAudioClient>,
    /// Per-host P2-3 receiver-driven RF-canary ABR state joining `DeskAudioClient` queuing
    /// excess into `RemoteMediaProvider`'s `Configure { max_kbps }` ceiling.
    desk_rf_abr: HashMap<String, remote_stream::RfCanaryAbrController>,
    /// Whether active remote desktop audio sessions are muted.
    desk_audio_muted: bool,
    /// Bounded LRU cache (`<= 32` entries) of compiled OS hardware cursors keyed by `(host, hash)` (`m7`).
    remote_custom_cursors: input::BoundedLruCache<(String, u64), winit::window::CustomCursor>,
    #[cfg(test)]
    pub(super) remote_cursor_applied: Vec<(OutputId, String, u64)>,
    /// Event-driven completion channel for off-UI-thread `+Repo` loads (paired with `self.wake`).
    repo_load_tx: mpsc::Sender<crate::providers::repo_scene::RepoLoadCompletion>,
    repo_load_rx: mpsc::Receiver<crate::providers::repo_scene::RepoLoadCompletion>,
    control_server: Option<ControlServer>,
    /// Per-output state; an output's entry goes when it closes.
    outputs: HashMap<OutputId, output::OutputState>,
    perf_hud_layer: LayerSurfaceId,
    perf_hud_pointer_captured: bool,
    empty_viewport_layer: LayerSurfaceId,
    empty_cue_pointer_captured: bool,
    last_tick_phase_ms: f64,
    last_providers_phase_ms: f64,
    prev_control_flow_poll: bool,
    had_window_event: bool,
    /// Last synced `TextRenderConfig` bits (`[gamma, softness, font_weight]`) to skip redundant
    /// `shared_atlas` mutex locks when compose text config has not changed.
    last_text_render_cfg: Option<[u32; 3]>,
    /// Last synced `compose.font_family` name so family swaps trigger one atlas rebuild.
    last_font_family: Option<String>,
    /// A full glyph atlas is due its rebuild and waiting, because it was replaced under an open
    /// repo scene too recently (said once in the log each time it starts).
    atlas_rebuild_held: bool,
    /// When the glyph atlas was last replaced with a repo scene open, which had the scene
    /// loaded again.
    atlas_replaced_under_scene_at: Option<Instant>,
    /// The compositor's count of glyph syncs when a frame was last asked for on the atlas's
    /// behalf, and how many turns in a row have asked since without it moving
    /// (`atlas_rebuild_wants_frames`).
    atlas_syncs_seen: u64,
    atlas_ticks_without_frame: u32,
    /// Cached `$HOME` value read once at startup (avoids per-frame `std::env::var("HOME")`).
    home_dir: Option<String>,
    window_titlebars: HashMap<WindowId, Arc<UiDrawList>>,
    /// Per-window cached TitleBar `Arc<UiDrawList>` keyed by exact visual inputs.
    titlebar_cache: HashMap<WindowId, render::CachedTitleBar>,
    pointer_router: PointerRouter,
    wayland: WaylandManager,
    wayland_cursors: HashMap<glyph_wayland::ClientId, CursorIcon>,
    /// Generalized GPU fence retirement queue (`on_submitted_work_done`) covering both Wayland
    /// DMA-BUF `BufferDone` releases and hardware media `SurfaceLease` (`IOSurface`/DMA-BUF) pools.
    gpu_retirer: crate::media::GpuFenceRetirer,
    frame_ring: Option<FrameRingManager>,
    palette: CommandPalette,
    palette_layer: LayerSurfaceId,
    /// Set when background window lifecycles or titles/app-ids change so an open palette
    /// re-hydrates its live jump targets on the next frame tick.
    palette_live_dirty: bool,
    /// The right-click menu (`app/context.rs`).
    context_menu: ContextMenu,
    context_menu_layer: LayerSurfaceId,
    /// The button whose press opened, ran or dismissed the context menu: its release is the
    /// menu's too, so it never reaches the window underneath.
    context_capture: Option<glyph_port::MouseButton>,
    wm_mod_cli_override: Option<StageModKey>,
    keybinds: KeybindRegistry,
    settings: SettingsWindow,
    settings_layer: LayerSurfaceId,
    guide: GuideWindow,
    guide_layer: LayerSurfaceId,
    viewer: FileViewerWindow,
    viewer_layer: LayerSurfaceId,
    spawn_modal: SpawnModalWindow,
    spawn_modal_layer: LayerSurfaceId,
    spawn_modal_pointer_captured: bool,
    /// Non-clickable overlay layer for the active input-capture 2 px accent perimeter and
    /// `y = 40` entry/resume banner (excluded from `hit_regions` so clicks pass straight through).
    capture_overlay_layer: LayerSurfaceId,
    /// Per-modal anchor output so an open modal stays bound to its opening output across
    /// multi-window focus switches.
    modal_outputs: ModalOutputs,
    /// Which Stage OS window currently holds OS keyboard focus (`None` while another OS app is
    /// focused or before the first `Focused(true)` event).
    app_os_focused_output: Option<OutputId>,
    /// Single owner of input-capture intent (`desk://` pane). Whether capture is currently in
    /// effect is derived via [`Self::active_capture_window`], never stored.
    input_capture: Option<WindowId>,
    /// Non-clickable entry/resume banner visibility (dismissed on first discrete forwarded input).
    capture_banner_visible: bool,
    /// Explicit user toggle for relative mouse lock (`ToggleRelativeMouse`).
    manual_relative_mouse: bool,
    /// Edge-detection cache of the last active `(output, window)` so [`Self::sync_capture_state`]
    /// fires `release_keys()` / IME / banner side effects strictly on transitions.
    capture_was_active: Option<(OutputId, WindowId)>,
    /// Output and window currently holding a live OS `CursorGrabMode::Locked` + remote relative
    /// pointer mode (`set_pointer_relative(true)`).
    relative_lock_active: Option<(OutputId, WindowId)>,
    /// Output and window where OS `CursorGrabMode::Locked` was refused; remembered until the
    /// derived desired relative target (`active_relative_mouse`) changes so we never retry/log at
    /// mouse rate.
    relative_lock_refused: Option<(OutputId, WindowId)>,
    /// Mouse buttons currently pressed on the captured desktop surface (supports simultaneous
    /// multi-button chords such as Right+Left).
    captured_buttons: Vec<glyph_port::MouseButton>,
    /// Last projected surface-local pointer position on the captured desktop stream.
    last_captured_local_pos: Vec2,
    /// Proxy kept for installing the macOS local `CapsLock` monitor on `on_resumed`.
    event_loop_proxy: Option<EventLoopProxy<HostUserEvent>>,
    /// Active macOS local `FlagsChanged` monitor handle (removed on exit/drop; no-op on Linux).
    macos_caps_monitor: crate::macos_capture::MacosCapsLockMonitor,
    /// Opt-in macOS `CGEventTap` handle (active strictly while `desk.macos_event_tap` is enabled
    /// and input capture is in effect; removed on pause/release/blur/close/error/quit/drop).
    macos_event_tap: crate::macos_capture::MacosEventTap,
    /// Output, window, and release chord currently owning an active macOS `CGEventTap`.
    event_tap_active: Option<(OutputId, WindowId, crate::keybinds::KeyChord)>,
    /// Output and window where starting the macOS `CGEventTap` was refused (missing permission
    /// or `CGEventTapCreate` failure); cleared when the desired capture target changes.
    event_tap_refused: Option<(OutputId, WindowId)>,
    /// Whether this session has already prompted macOS for Accessibility permission once.
    #[cfg(any(target_os = "macos", test))]
    accessibility_prompted: bool,
    #[cfg(test)]
    pub(crate) test_accessibility_trusted: bool,
    #[cfg(test)]
    pub(crate) test_accessibility_prompts: usize,
    #[cfg(test)]
    pub(crate) test_event_tap_starts: Vec<crate::keybinds::KeyChord>,
    #[cfg(test)]
    pub(crate) test_event_tap_stops: usize,
    #[cfg(test)]
    pub(crate) test_event_tap_should_fail: bool,
    #[cfg(test)]
    pub(crate) test_event_tap_running: bool,
    pending_agent_spawns: HashMap<u64, PendingAgentSpawn>,
    /// In-flight `OP_SEND` fleet requests dispatched from an `AgentChatProvider` composer
    /// (`ticket -> (surface_id, sent_text)` so failed sends restore the user's draft).
    pending_chat_sends: HashMap<u64, (SurfaceId, String)>,
    /// Ownership map `chat_win -> parent_terminal_win` so closing a terminal closes its companion
    /// `AgentChat` (even when popped out side-by-side) and closing a chat alone records dismissal.
    chat_companions: HashMap<WindowId, WindowId>,
    /// Terminal windows whose auto-attached `AgentChat` the user explicitly closed (prevents
    /// `fleet.auto_attach_chat` from re-mounting until the user manually re-opens chat).
    dismissed_auto_attach_chats: HashSet<WindowId>,
    hovered_link: Option<links::HoveredTerminalLink>,
    hovered_link_gen: u64,
    /// Cached link-underlined `Arc<Screen>` keyed by `(screen_id, screen.generation, hovered_link_gen, config_gen)`.
    hovered_link_screen: Option<links::CachedHoveredLinkScreen>,
    link_click_captured: bool,
    remote_file_fetcher: Option<Box<dyn RemoteFileFetcher>>,
    pending_remote_files: HashMap<u64, links::PendingRemoteFile>,
    loopback_bridge: Box<dyn RemoteLoopbackBridge>,
    url_opener: fn(&str) -> Result<(), String>,
    launcher: AppLauncher,
    metrics: StageMetrics,
    diagnostics: StageDiagnostics,
    fleet: FleetBridge,
    fleet_dirty: Arc<AtomicBool>,
    /// Peer hosts whose groups the directory was last told about.
    remote_hosts: Vec<String>,
    /// Keys whose press the host consumed (WM binding or palette): their release is consumed too.
    swallowed_keys: HashSet<KeyCode>,
    /// The window each held key's press went to; its repeats go nowhere else.
    key_press_window: HashMap<KeyCode, WindowId>,
    modifiers: ModifierTracker,
    cursor_pos: HashMap<WinitWindowId, Vec2>,
    pointer_output: Option<OutputId>,
    left_mouse_down: bool,
    alt_orbit_drag: Option<(OutputId, Vec2)>,
    next_surface_id: u64,
    next_texture_id: u64,
    next_layer_id: u64,
    next_output_index: usize,
    start_time: Instant,
    last_tick: Instant,
    booted: bool,
    shutting_down: bool,
    persist_disabled: bool,
    boot_error: Option<String>,
}

impl StageApp {
    #[must_use]
    pub fn new(
        opts: StageOptions,
        wake: Arc<dyn Fn() + Send + Sync>,
        launcher: AppLauncher,
    ) -> Self {
        let terms = terminals::StageTerminals::new(&opts.termd_ns, Arc::clone(&wake));
        Self::with_terminals(opts, wake, launcher, terms)
    }

    #[cfg(test)]
    pub(super) fn with_hub_options(
        opts: StageOptions,
        wake: Arc<dyn Fn() + Send + Sync>,
        launcher: AppLauncher,
        options: term_session::HubOptions,
    ) -> Self {
        let terms =
            terminals::StageTerminals::with_hub_options(&opts.termd_ns, Arc::clone(&wake), options);
        Self::with_terminals(opts, wake, launcher, terms)
    }

    fn with_terminals(
        opts: StageOptions,
        wake: Arc<dyn Fn() + Send + Sync>,
        launcher: AppLauncher,
        terms: terminals::StageTerminals,
    ) -> Self {
        let now = Instant::now();
        let palette = CommandPalette::new(opts.wm_mod);
        let wm_mod_cli_override = opts.wm_mod_explicit.then_some(opts.wm_mod);
        let keybinds = KeybindRegistry::default_for(opts.wm_mod);
        let state_path = resolve_state_path(opts.state_path.as_deref(), &opts.termd_ns);
        let resolved_paths = resolve_stage_paths_from_env(&opts);
        let config_path = resolved_paths.config_path;
        let isolated_config_seed = resolved_paths.config_seed_from;
        let diagnostics =
            StageDiagnostics::new(opts.log_path.as_ref().map(|p| p.display().to_string()));
        let ui_plugins = UiPluginHost::new(PluginConfig {
            enabled: opts.dev_plugins,
            allow_dir: opts.plugin_dir.clone(),
            initial_plugin: opts.ui_plugin.clone(),
        });
        let (repo_load_tx, repo_load_rx) = mpsc::channel();
        let live_config = StageLiveConfig::default();
        let mut screens = ScreenSet::new();
        screens.set_traffic_light_layout(
            crate::macos_traffic_lights::TrafficLightLayout::for_chrome(
                live_config.wm.pad,
                live_config.theme.titlebar_height,
            ),
        );
        let mut wm = WmState::new();
        wm.set_titlebar_height(live_config.theme.titlebar_height);
        Self {
            opts,
            wake,
            gpu: None,
            shared_pipelines: None,
            shared_atlas: None,
            compositor: None,
            clipboard: None,
            pending_paste_reqs: HashMap::new(),
            next_clipboard_req_id: 1,
            screens,
            wm,
            animator: WindowAnimator::new(),
            closing_ghosts: crate::closing_ghost::ClosingGhostSet::new(),
            drag: DragController::new(),
            default_dock_folds: BTreeMap::new(),
            default_dock_machine_folds: BTreeSet::new(),
            kill_arm: ArmedKillState::new(),
            autosave: StateAutosave::new(),
            state_path,
            pane_font_sizes: BTreeMap::new(),
            config_path,
            isolated_config_seed,
            live_config,
            config_gen: 0,
            shader_gen: 0,
            shader_errors: BTreeMap::new(),
            config_status: config::ConfigStatus::Clean,
            config_read: None,
            watchers: StageWatchers::default(),
            ui_plugins,
            plugin_watcher: None,
            templates: BTreeMap::new(),
            template_pointer_captured: false,
            probes: BTreeMap::new(),
            debug_overlay: DebugOverlayFlags::default(),
            env_profile_enabled: false,
            terms,
            providers: HashMap::new(),
            remote_scenes: HashMap::new(),
            desk_audio: HashMap::new(),
            desk_rf_abr: HashMap::new(),
            desk_audio_muted: false,
            remote_custom_cursors: input::BoundedLruCache::new(input::REMOTE_CURSOR_CACHE_CAP),
            #[cfg(test)]
            remote_cursor_applied: Vec::new(),
            repo_load_tx,
            repo_load_rx,
            control_server: None,
            outputs: HashMap::new(),
            perf_hud_layer: LayerSurfaceId(u64::MAX - 1),
            perf_hud_pointer_captured: false,
            empty_viewport_layer: LayerSurfaceId(u64::MAX - 6),
            empty_cue_pointer_captured: false,
            last_tick_phase_ms: 0.0,
            last_providers_phase_ms: 0.0,
            prev_control_flow_poll: false,
            had_window_event: false,
            last_text_render_cfg: None,
            last_font_family: None,
            atlas_rebuild_held: false,
            atlas_replaced_under_scene_at: None,
            atlas_syncs_seen: 0,
            atlas_ticks_without_frame: 0,
            home_dir: std::env::var("HOME").ok(),
            window_titlebars: HashMap::new(),
            titlebar_cache: HashMap::new(),
            pointer_router: PointerRouter::new(),
            wayland: WaylandManager::disabled(),
            wayland_cursors: HashMap::new(),
            gpu_retirer: crate::media::GpuFenceRetirer::new(),
            frame_ring: None,
            palette,
            palette_layer: LayerSurfaceId(u64::MAX),
            palette_live_dirty: false,
            context_menu: ContextMenu::default(),
            context_menu_layer: LayerSurfaceId(u64::MAX - 5),
            context_capture: None,
            wm_mod_cli_override,
            keybinds,
            settings: SettingsWindow::new(),
            settings_layer: LayerSurfaceId(u64::MAX - 2),
            guide: GuideWindow::new(),
            guide_layer: LayerSurfaceId(u64::MAX - 3),
            viewer: FileViewerWindow::new(),
            viewer_layer: LayerSurfaceId(u64::MAX - 4),
            spawn_modal: SpawnModalWindow::new(),
            spawn_modal_layer: LayerSurfaceId(u64::MAX - 7),
            spawn_modal_pointer_captured: false,
            capture_overlay_layer: LayerSurfaceId(u64::MAX - 8),
            modal_outputs: ModalOutputs::default(),
            app_os_focused_output: None,
            input_capture: None,
            capture_banner_visible: false,
            manual_relative_mouse: false,
            capture_was_active: None,
            relative_lock_active: None,
            relative_lock_refused: None,
            captured_buttons: Vec::new(),
            last_captured_local_pos: Vec2::ZERO,
            event_loop_proxy: None,
            macos_caps_monitor: crate::macos_capture::MacosCapsLockMonitor::default(),
            macos_event_tap: crate::macos_capture::MacosEventTap::default(),
            event_tap_active: None,
            event_tap_refused: None,
            #[cfg(any(target_os = "macos", test))]
            accessibility_prompted: false,
            #[cfg(test)]
            test_accessibility_trusted: false,
            #[cfg(test)]
            test_accessibility_prompts: 0,
            #[cfg(test)]
            test_event_tap_starts: Vec::new(),
            #[cfg(test)]
            test_event_tap_stops: 0,
            #[cfg(test)]
            test_event_tap_should_fail: false,
            #[cfg(test)]
            test_event_tap_running: false,
            pending_agent_spawns: HashMap::new(),
            pending_chat_sends: HashMap::new(),
            chat_companions: HashMap::new(),
            dismissed_auto_attach_chats: HashSet::new(),
            hovered_link: None,
            hovered_link_gen: 0,
            hovered_link_screen: None,
            link_click_captured: false,
            remote_file_fetcher: None,
            pending_remote_files: HashMap::new(),
            loopback_bridge: Box::new(SshLoopbackBridge::new()),
            url_opener: open_url_locally,
            launcher,
            metrics: StageMetrics::with_start(now),
            diagnostics,
            fleet: FleetBridge::disabled(),
            fleet_dirty: Arc::new(AtomicBool::new(false)),
            remote_hosts: Vec::new(),
            swallowed_keys: HashSet::new(),
            key_press_window: HashMap::new(),
            modifiers: ModifierTracker::new(),
            cursor_pos: HashMap::new(),
            pointer_output: None,
            left_mouse_down: false,
            alt_orbit_drag: None,
            next_surface_id: 1,
            next_texture_id: 1,
            next_layer_id: 1000,
            next_output_index: 1,
            start_time: now,
            last_tick: now,
            booted: false,
            shutting_down: false,
            persist_disabled: false,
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

    /// Active monospace aspect ratio (`advance / em_height`) from the live compositor font,
    /// falling back to [`crate::providers::terminal::DEFAULT_FONT_ASPECT`] in headless tests.
    pub(super) fn compositor_font_aspect(&self) -> f32 {
        self.compositor
            .as_ref()
            .and_then(|c| c.font())
            .map(|f| f.aspect)
            .filter(|a| a.is_finite() && *a > 0.2 && *a <= 1.2)
            .unwrap_or(crate::providers::terminal::DEFAULT_FONT_ASPECT)
    }

    /// Primary output (lowest live [`OutputId`], i.e. the first opened window unless closed).
    pub(super) fn primary_output_id(&self) -> Option<OutputId> {
        self.wm.outputs.keys().next().copied()
    }

    /// Canonical predicate for whether `output_id` acts as the primary output for `stage.json`
    /// dock sync and top-level v1 fold mirroring.
    pub(super) fn is_primary_output(&self, output_id: OutputId) -> bool {
        self.wm.outputs.len() <= 1 || self.primary_output_id() == Some(output_id)
    }

    /// Borrow `output_id`'s per-output [`DockController`].
    pub(super) fn dock_for(&self, output_id: OutputId) -> Option<&DockController> {
        self.outputs.get(&output_id).map(|o| &o.dock)
    }

    /// Mutably borrow `output_id`'s per-output [`DockController`].
    pub(super) fn dock_for_mut(&mut self, output_id: OutputId) -> Option<&mut DockController> {
        self.outputs.get_mut(&output_id).map(|o| &mut o.dock)
    }

    /// Effective [`crate::dock::DockConfig`] for `output_id`, falling back to
    /// `&self.live_config.dock` when `output_id` has no installed HUD state yet.
    pub(super) fn dock_config_for(&self, output_id: OutputId) -> &crate::dock::DockConfig {
        self.outputs
            .get(&output_id)
            .map_or(&self.live_config.dock, |o| o.dock.config())
    }

    /// Whether machine section `host` is collapsed in `output_id`'s dock `GROUPS` tree (falling
    /// back to `default_dock_machine_folds` when `output_id` has no installed dock controller).
    pub(super) fn is_machine_collapsed_for(&self, output_id: Option<OutputId>, host: &str) -> bool {
        if let Some(dock) = output_id.and_then(|id| self.dock_for(id)) {
            dock.is_machine_collapsed(host)
        } else {
            let key = host.trim().to_ascii_lowercase();
            self.default_dock_machine_folds.contains(&key)
        }
    }

    fn resolve_modal_owner(&self, owner: Option<OutputId>) -> Option<OutputId> {
        owner
            .or_else(|| self.active_overlay_output())
            .filter(|id| self.wm.outputs.contains_key(id))
    }

    pub(super) fn palette_owner(&self) -> Option<OutputId> {
        self.palette
            .is_open()
            .then(|| self.resolve_modal_owner(self.modal_outputs.palette))
            .flatten()
    }

    pub(super) fn settings_owner(&self) -> Option<OutputId> {
        self.settings
            .is_open()
            .then(|| self.resolve_modal_owner(self.modal_outputs.settings))
            .flatten()
    }

    pub(super) fn guide_owner(&self) -> Option<OutputId> {
        self.guide
            .is_open()
            .then(|| self.resolve_modal_owner(self.modal_outputs.guide))
            .flatten()
    }

    pub(super) fn viewer_owner(&self) -> Option<OutputId> {
        self.viewer
            .is_open()
            .then(|| self.resolve_modal_owner(self.modal_outputs.viewer))
            .flatten()
    }

    pub(super) fn spawn_modal_owner(&self) -> Option<OutputId> {
        self.spawn_modal
            .is_open()
            .then(|| self.resolve_modal_owner(self.modal_outputs.spawn_modal))
            .flatten()
    }

    pub(super) fn palette_open_on(&self, output_id: OutputId) -> bool {
        self.palette_owner() == Some(output_id)
    }

    pub(super) fn settings_open_on(&self, output_id: OutputId) -> bool {
        self.settings_owner() == Some(output_id)
    }

    pub(super) fn guide_open_on(&self, output_id: OutputId) -> bool {
        self.guide_owner() == Some(output_id)
    }

    pub(super) fn viewer_open_on(&self, output_id: OutputId) -> bool {
        self.viewer_owner() == Some(output_id)
    }

    pub(super) fn spawn_modal_open_on(&self, output_id: OutputId) -> bool {
        self.spawn_modal_owner() == Some(output_id)
    }

    pub(super) fn close_palette(&mut self) {
        self.palette.close();
        self.modal_outputs.palette = None;
        self.sync_capture_state();
    }

    /// True when `output_id` is currently in Overview mode.
    pub(super) fn output_in_overview(&self, output_id: OutputId) -> bool {
        self.wm.outputs.get(&output_id).is_some_and(|o| o.overview)
    }

    /// True when the active output is currently in Overview mode.
    pub(super) fn active_output_in_overview(&self) -> bool {
        self.wm
            .seat
            .active_output
            .is_some_and(|o| self.output_in_overview(o))
    }

    /// Whether a blocking chrome overlay or UI text input owns keyboard focus on `output_id`,
    /// preventing content zoom chords from silently scaling a background pane on `output_id`.
    pub(super) fn zoom_blocked_by_chrome_on(&self, output_id: OutputId) -> bool {
        self.palette_open_on(output_id)
            || self.spawn_modal_open_on(output_id)
            || self.context_menu.is_open()
            || self.settings_open_on(output_id)
            || self.active_ui_text_target_on(output_id).is_some()
    }

    /// Whether a blocking chrome overlay or UI text input owns keyboard focus on the active
    /// output, preventing content zoom chords from silently scaling a background pane.
    pub(super) fn zoom_blocked_by_chrome(&self) -> bool {
        match self.active_overlay_output() {
            Some(out) => self.zoom_blocked_by_chrome_on(out),
            None => {
                self.palette.is_open()
                    || self.spawn_modal.is_open()
                    || self.context_menu.is_open()
                    || self.settings.is_open()
                    || self.active_ui_text_target().is_some()
            }
        }
    }

    /// Which Stage UI text field currently owns text input focus on `output_id` (matching
    /// `on_ime_commit` precedence), or `None` when keyboard input on `output_id` targets a
    /// window surface.
    pub(super) fn active_ui_text_target_on(&self, output_id: OutputId) -> Option<PasteTarget> {
        if self.palette_open_on(output_id) {
            Some(PasteTarget::Palette)
        } else if self.spawn_modal_open_on(output_id) {
            Some(PasteTarget::SpawnModal)
        } else if self.viewer_open_on(output_id) && self.viewer.is_search_focused() {
            Some(PasteTarget::ViewerSearch)
        } else if self.guide_open_on(output_id) && self.guide.is_search_focused() {
            Some(PasteTarget::GuideSearch)
        } else if self.settings_open_on(output_id)
            && !self.settings.is_recording()
            && (self.settings.is_editing_text() || self.settings.is_search_focused())
        {
            Some(PasteTarget::SettingsText)
        } else {
            None
        }
    }

    /// Which Stage UI text field currently owns text input focus on the active output.
    pub(super) fn active_ui_text_target(&self) -> Option<PasteTarget> {
        if let Some(out) = self.active_overlay_output() {
            return self.active_ui_text_target_on(out);
        }
        if self.palette.is_open() {
            Some(PasteTarget::Palette)
        } else if self.spawn_modal.is_open() {
            Some(PasteTarget::SpawnModal)
        } else if self.viewer.is_open() && self.viewer.is_search_focused() {
            Some(PasteTarget::ViewerSearch)
        } else if self.guide.is_open() && self.guide.is_search_focused() {
            Some(PasteTarget::GuideSearch)
        } else if self.settings.is_open()
            && !self.settings.is_recording()
            && (self.settings.is_editing_text() || self.settings.is_search_focused())
        {
            Some(PasteTarget::SettingsText)
        } else {
            None
        }
    }

    /// Keep macOS `WindowExtMacOS::set_option_as_alt` aligned with focus: `None` while any Stage
    /// UI text field is focused (so Option-composed characters work in search/palette/settings),
    /// otherwise the configured `terminal.macos_option_as_alt` mode.
    pub(super) fn sync_macos_option_as_alt(&mut self) {
        let mode = if self.active_ui_text_target().is_some() {
            crate::live_config::MacosOptionAsAlt::None
        } else if self.active_capture_window().is_some() {
            crate::live_config::MacosOptionAsAlt::Both
        } else {
            self.live_config.terminal.macos_option_as_alt
        };
        self.screens.sync_macos_option_as_alt(mode);
    }
    pub(super) fn on_macos_caps_lock_toggle(&mut self, event_loop: Option<&ActiveEventLoop>) {
        let Some(output_id) = self.app_os_focused_output.or(self.wm.seat.active_output) else {
            return;
        };
        for state in [
            winit::event::ElementState::Pressed,
            winit::event::ElementState::Released,
        ] {
            self.on_key_parts(
                event_loop,
                output_id,
                &crate::input::KeyParts {
                    physical_key: winit::keyboard::PhysicalKey::Code(KeyCode::CapsLock),
                    logical_key: winit::keyboard::Key::Named(winit::keyboard::NamedKey::CapsLock),
                    text: None,
                    state,
                    repeat: false,
                },
            );
        }
    }
}

impl Drop for StageApp {
    fn drop(&mut self) {
        self.macos_caps_monitor.stop();
        self.release_capture_on_shutdown();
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

impl StageApp {
    #[inline(never)]
    fn on_exiting(&mut self) {
        self.macos_caps_monitor.stop();
        self.release_capture_on_shutdown();
        // Flush any dirty debounced layout before latching `shutting_down` so OS-initiated exits
        // bypassing `CloseRequested` (e.g. macOS Cmd+Q) never drop recent layout changes.
        if self.booted && !self.shutting_down && self.autosave.is_dirty() {
            self.save_state_now();
        }
        self.shutting_down = true;
        for provider in self.providers.values_mut() {
            if let HostProvider::Scene3D(scene3d) = provider {
                scene3d.cancel_pending_load();
            }
        }
        if let Some(gpu) = self.gpu.as_ref() {
            let (_, releases) = self.gpu_retirer.wait_and_flush(gpu);
            for (surface, buffer_id, commit_id) in releases.wayland {
                self.wayland
                    .send(glyph_wayland::WaylandCommand::BufferDone {
                        surface,
                        buffer_id,
                        commit_id,
                    });
            }
            if let Some(ring) = self.frame_ring.as_ref() {
                for (port, iosurface_id, serial) in releases.surface_port {
                    ring.send(
                        port,
                        glyph_port::SurfacePortResponse::GpuFrameReleased {
                            iosurface_id,
                            serial,
                        },
                    );
                }
            }
        } else {
            self.flush_completed_gpu_releases();
        }
        if let Some(comp) = self.compositor.as_ref() {
            comp.save_pipeline_cache();
        }
        self.watchers = StageWatchers::default();
        self.plugin_watcher = None;
        self.loopback_bridge.cleanup();
        // Drop `FleetBridge` and `HostClipboard` (joining worker threads) and every OS window
        // BEFORE winit disconnects `wl_display`.
        self.fleet = FleetBridge::disabled();
        self.clipboard = None;
        self.screens.clear();
    }

    #[inline(never)]
    fn on_resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.booted {
            return;
        }
        if let Err(err) = self.boot(event_loop) {
            log::error!("glyph-host: boot failed: {err}");
            self.boot_error = Some(err);
            event_loop.exit();
            return;
        }
        let stripped = crate::macos_capture::strip_macos_menu_equivalents();
        if stripped > 0 {
            log::debug!("glyph-host: stripped {stripped} default macOS menu key equivalents");
        }
        if let Some(proxy) = self.event_loop_proxy.clone() {
            self.macos_caps_monitor = crate::macos_capture::MacosCapsLockMonitor::install(proxy);
        }
    }

    #[inline(never)]
    fn on_user_event(&mut self, event_loop: &ActiveEventLoop, event: HostUserEvent) {
        // A wake ticks in `about_to_wait`, which `winit` always invokes right after `user_event`
        // (ticking here too would run two full ticks and 2x-count `wake_hz`). Hardware VSync
        // updates cached refresh duration and requests a redraw so `RedrawRequested` fires on the
        // very next line of `winit`'s `cleared()` in the same turn. A termination signal takes the
        // normal exit path, where `exiting` saves the layout.
        match event {
            HostUserEvent::Wake => {}
            HostUserEvent::Exit => event_loop.exit(),
            HostUserEvent::Vsync {
                output_id,
                timestamp,
                duration,
            } => {
                if self.booted {
                    self.handle_output_vsync(output_id, timestamp, duration);
                }
            }
            HostUserEvent::MacosCapsLock => {
                if self.booted {
                    self.on_macos_caps_lock_toggle(Some(event_loop));
                }
            }
            HostUserEvent::MacosTapKey(tap_ev) => {
                if self.booted {
                    self.on_macos_tap_key(Some(event_loop), tap_ev);
                }
            }
            HostUserEvent::MacosTapReleaseCapture { code } => {
                if self.booted {
                    self.on_macos_tap_release_capture(code);
                }
            }
            HostUserEvent::MacosTapDisabledByTimeout => {
                if self.booted {
                    self.on_macos_tap_disabled_by_timeout();
                }
            }
        }
    }

    #[inline(never)]
    fn on_about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if !self.booted {
            return;
        }
        self.tick_and_schedule(event_loop);
    }

    #[inline(never)]
    fn on_window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WinitWindowId,
        event: WindowEvent,
    ) {
        self.handle_window_event(event_loop, window_id, event);
    }
}

/// Thin `winit::application::ApplicationHandler` bridge keeping `StageApp` callbacks
/// out-of-line (`#[inline(never)]`) so `winit`'s monomorphized Wayland/X11 dispatch loops
/// do not inline `StageApp` method bodies into `run_stage_app`.
struct WinitBridge<'a>(&'a mut StageApp);

impl ApplicationHandler<HostUserEvent> for WinitBridge<'_> {
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.0.on_exiting();
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.0.on_resumed(event_loop);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: HostUserEvent) {
        self.0.on_user_event(event_loop, event);
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.0.on_about_to_wait(event_loop);
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WinitWindowId,
        event: WindowEvent,
    ) {
        self.0.on_window_event(event_loop, window_id, event);
    }

    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _device_id: DeviceId,
        event: DeviceEvent,
    ) {
        if let DeviceEvent::MouseMotion { delta: (dx, dy) } = event {
            self.0.on_device_mouse_motion(dx, dy);
        }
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
    let exit_proxy = event_loop.create_proxy();
    if let Err(err) = crate::signals::exit_on_signals(move || {
        let _ = exit_proxy.send_event(HostUserEvent::Exit);
    }) {
        log::warn!("glyph-host: cannot watch termination signals: {err}");
    }
    let mut app = StageApp::new(opts, wake, AppLauncher::with_default_path());
    app.event_loop_proxy = Some(event_loop.create_proxy());
    app.screens.set_event_loop_proxy(event_loop.create_proxy());
    let mut bridge = WinitBridge(&mut app);
    event_loop
        .run_app(&mut bridge)
        .map_err(|e| format!("winit event loop error: {e}"))?;
    if let Some(err) = app.boot_error.take() {
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;

    use super::*;

    /// Draws one frame of a terminal through `app`'s compositor: `count` letters, each under
    /// a stack of combining marks that spells its number, from `from` up. A stack nobody has
    /// drawn before takes room of its own in the glyph atlas.
    pub(super) fn draw_mark_stacks(
        app: &mut StageApp,
        gpu: &glyph_gpu::gpu::GpuContext,
        from: usize,
        count: usize,
    ) {
        use term_cells::{Cell, Screen, CLUSTER_BASE};

        let marks: Vec<char> = (0x0300u32..0x0370).filter_map(char::from_u32).collect();
        let m = marks.len();
        let mut screen = Screen::new(40, 2);
        for (col, n) in (from..from + count).enumerate() {
            let mut text = String::from("a");
            for digit in [n % m, (n / m) % m, (n / (m * m)) % m] {
                text.push(marks[digit]);
            }
            text.extend((0..9).map(|k| marks[(k * 7 + 3) % m]));
            screen.clusters.push(text);
            screen.row_mut(0)[col] = Cell {
                content: CLUSTER_BASE + col as u32,
                ..Cell::BLANK
            };
        }
        screen.touch_row(0);
        let window = glyph_compose::WindowDraw {
            id: glyph_wm::WindowId(1),
            transform: glyph_wm::Transform3D::from_translation(glam::Vec3::new(0.0, 240.0, 0.0)),
            bounds: glyph_wm::Bounds3D::flat(320.0, 200.0),
            clip: None,
            focused: true,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: glyph_compose::WindowContent::Terminal {
                screen: &screen,
                cell_size: (8.0, 16.0),
                cursor_visible: false,
                cursor_focused: false,
                selection: None,
            },
            overlays: &[],
            glyph_mode: None,
        };
        let frame = glyph_compose::ComposeFrame {
            output_id: glyph_wm::OutputId(1),
            camera: crate::screens::default_camera_for_viewport((320.0, 240.0)),
            clear_color: [0.05, 0.06, 0.09, 1.0],
            windows: &[window],
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        };
        app.compositor
            .as_mut()
            .expect("the compositor")
            .try_render_to_rgba_scaled_with_bg(gpu, 320, 240, 1.0, &frame, |_, _, _, _, _, _| false)
            .expect("compositor offscreen render succeeds");
    }

    /// Draws frames of forty new mark stacks, from `from` up, until `app`'s glyph atlas is full.
    pub(super) fn fill_glyph_atlas(
        app: &mut StageApp,
        gpu: &glyph_gpu::gpu::GpuContext,
        from: usize,
    ) {
        let full = |app: &StageApp| {
            app.shared_atlas
                .as_ref()
                .expect("the shared atlas")
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_full()
        };
        let mut drawn = 0;
        while !full(app) {
            assert!(drawn < 8_000, "{drawn} new stacks did not fill the atlas");
            draw_mark_stacks(app, gpu, from + drawn, 40);
            drawn += 40;
        }
    }

    pub(super) struct ScratchDir(pub(super) PathBuf);

    impl ScratchDir {
        pub(super) fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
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
    fn pre_boot_sentinel_layer_ids_are_all_distinct() {
        let dir = ScratchDir::new("layer-sentinels");
        let opts = StageOptions {
            state_path: Some(dir.0.join("state.json")),
            config_path: Some(dir.0.join("stage.json")),
            ..StageOptions::default()
        };
        let launcher = AppLauncher::with_dirs(dir.0.join("apps.json"), Vec::<PathBuf>::new());
        let app = StageApp::new(opts, Arc::new(|| {}), launcher);
        let ids = [
            app.palette_layer,
            app.perf_hud_layer,
            app.settings_layer,
            app.guide_layer,
            app.viewer_layer,
            app.context_menu_layer,
            app.empty_viewport_layer,
            app.spawn_modal_layer,
        ];
        let unique: HashSet<LayerSurfaceId> = ids.into_iter().collect();
        assert_eq!(
            unique.len(),
            ids.len(),
            "all pre-boot sentinel layer IDs must be distinct: {ids:?}"
        );
    }
}
