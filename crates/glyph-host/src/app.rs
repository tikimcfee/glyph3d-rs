//! `winit::application::ApplicationHandler` driving `WmState`, live `TerminalProvider`s,
//! live 3D `Scene3DProvider`s, nested Wayland / SHM `FrameRing` / remote pixel surfaces,
//! native `glyph-ui` HUD layer surfaces and command palette, Unix-socket `ControlPort`,
//! smooth camera/strip interpolation, and multi-output `StageCompositor::render`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use glam::Vec2;
use glyph_compose::{
    ComposeFrame, HudLayerDraw, StageCompositor, StageTarget, WindowContent, WindowDraw,
};
use glyph_gpu::gpu::GpuContext;
use glyph_port::{
    CompositorMessage, ControlCommand, ControlResponse, SurfaceInput, SurfaceMessage, WmEvent,
};
use glyph_ui::{
    build_minimap, build_palette, build_status_bar, build_title_bar, MinimapModel, MinimapWindow,
    MinimapWorkspace, StatusBarModel, ThemeTokens, TitleBarModel, UiDrawList,
};
use glyph_wm::{
    CameraProjection, KeyboardInteractivity, LayerAnchor, LayerSurface, LayerSurfaceId, LayerZ,
    OutputId, Rect2D, SurfaceId, WindowId, WindowSpec, WmAction, WmEffect, WmState, WorkspaceId,
};
use term_cells::Screen;
use winit::application::ApplicationHandler;
use winit::event::{ElementState, Ime, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::window::WindowId as WinitWindowId;

use crate::control_server::{handle_wm_control, ControlServer};
use crate::input::{
    apply_alt_orbit_drag, key_event_to_surface_input, match_wm_keybind, modifiers_from_winit,
    mouse_button_from_winit, HostKeyCommand, HudHitRegion, PointerRouter,
};
use crate::palette::{parse_palette_hit, CommandPalette, PaletteOutcome};
use crate::providers::frame_ring::{resolve_surface_socket, RingRoute};
use crate::providers::wayland::{
    reap_spawned_wayland_apps, spawn_wayland_app_with_runtime, wayland_child_env_with_runtime,
    WaylandRoute,
};
use crate::providers::{
    spawn_remote_tty, ExternalRingProvider, FrameRingManager, HostProvider, ProviderCounts,
    RemoteStreamProvider, Scene3DProvider, TerminalHub, WaylandManager, WaylandSurfaceProvider,
};
use crate::screens::{default_camera_for_viewport, ScreenSet};
use crate::StageOptions;

const CLEAR_COLOR: [f32; 4] = [0.05, 0.06, 0.09, 1.0];
/// Command palette card size (logical px) and its top offset as a fraction of output height.
const PALETTE_SIZE: (f32, f32) = (560.0, 360.0);
const PALETTE_TOP_FRACTION: f32 = 0.18;

/// Centered rect of the command palette overlay on an output of `viewport` logical size.
#[must_use]
pub fn palette_rect(viewport: (f32, f32)) -> Rect2D {
    let w = PALETTE_SIZE.0.min((viewport.0 - 40.0).max(1.0));
    let h = PALETTE_SIZE.1.min((viewport.1 - 80.0).max(1.0));
    let x = ((viewport.0 - w) * 0.5).max(0.0);
    let y = (viewport.1 * PALETTE_TOP_FRACTION).min((viewport.1 - h).max(0.0));
    Rect2D::new(x, y, w, h)
}

/// Split a `--stage-app` entry into argv (whitespace-separated; no shell quoting).
#[must_use]
pub fn launch_argv(spec: &str) -> Vec<String> {
    spec.split_whitespace().map(str::to_owned).collect()
}

/// User events waking the `winit` event loop from background threads (zero polling).
#[derive(Debug)]
pub enum HostUserEvent {
    Wake,
}

#[derive(Clone, Copy, Debug)]
struct OutputHudIds {
    status_bar: LayerSurfaceId,
    minimap: LayerSurfaceId,
}

/// Top-level `glyph-host` multi-output compositor application.
pub struct StageApp {
    opts: StageOptions,
    proxy: EventLoopProxy<HostUserEvent>,
    gpu: Option<GpuContext>,
    compositor: Option<StageCompositor>,
    screens: ScreenSet,
    wm: WmState,
    theme: ThemeTokens,
    terminal_hub: Option<TerminalHub>,
    providers: HashMap<SurfaceId, HostProvider>,
    control_server: Option<ControlServer>,
    output_huds: HashMap<OutputId, OutputHudIds>,
    hud_hit_regions: HashMap<OutputId, Vec<HudHitRegion>>,
    window_titlebars: HashMap<WindowId, UiDrawList>,
    pointer_router: PointerRouter,
    wayland: WaylandManager,
    frame_ring: Option<FrameRingManager>,
    palette: CommandPalette,
    palette_layer: LayerSurfaceId,
    /// Keys whose press the host consumed (WM binding or palette): their release is consumed too.
    swallowed_keys: HashSet<KeyCode>,
    modifiers: ModifiersState,
    cursor_pos: HashMap<WinitWindowId, Vec2>,
    alt_orbit_drag: Option<(OutputId, Vec2)>,
    next_surface_id: u64,
    next_texture_id: u64,
    next_layer_id: u64,
    next_output_index: usize,
    start_time: Instant,
    last_tick: Instant,
    booted: bool,
    pending_add_output: bool,
    boot_error: Option<String>,
}

impl StageApp {
    #[must_use]
    pub fn new(opts: StageOptions, proxy: EventLoopProxy<HostUserEvent>) -> Self {
        let now = Instant::now();
        let palette = CommandPalette::new(opts.wm_mod);
        Self {
            opts,
            proxy,
            gpu: None,
            compositor: None,
            screens: ScreenSet::new(),
            wm: WmState::new(),
            theme: ThemeTokens::default(),
            terminal_hub: None,
            providers: HashMap::new(),
            control_server: None,
            output_huds: HashMap::new(),
            hud_hit_regions: HashMap::new(),
            window_titlebars: HashMap::new(),
            pointer_router: PointerRouter::new(),
            wayland: WaylandManager::disabled(),
            frame_ring: None,
            palette,
            palette_layer: LayerSurfaceId(u64::MAX),
            swallowed_keys: HashSet::new(),
            modifiers: ModifiersState::empty(),
            cursor_pos: HashMap::new(),
            alt_orbit_drag: None,
            next_surface_id: 1,
            next_texture_id: 1,
            next_layer_id: 1000,
            next_output_index: 1,
            start_time: now,
            last_tick: now,
            booted: false,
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
                    log::error!("glyph-host: failed starting control server: {err}");
                }
            }
        }

        // Bind the out-of-process SHM `FrameRing` SurfacePort.
        let surface_sock = resolve_surface_socket(self.opts.surface_socket.as_deref());
        match FrameRingManager::bind(surface_sock, self.make_wake_fn()) {
            Ok(ring) => self.frame_ring = Some(ring),
            Err(err) => log::warn!("glyph-host: SurfacePort unavailable: {err}"),
        }

        // Start the nested Wayland compositor before terminals so they inherit its display.
        self.wayland = WaylandManager::start(
            self.opts.wayland_display.as_deref(),
            initial_size,
            self.make_wake_fn(),
        );
        self.palette_layer = self.alloc_layer_id();

        // Connect to `g3d-termd` namespace (gracefully falls back offline if not running).
        let wake = self.make_wake_fn();
        let mut hub = TerminalHub::connect(self.opts.termd_ns.clone(), wake);
        if let Some(display) = self.wayland.display() {
            let runtime_dir = self.wayland.runtime_dir();
            hub.set_spawn_env(wayland_child_env_with_runtime(
                display,
                runtime_dir.as_deref(),
            ));
        }
        let mut next_sid = self.next_surface_id;
        let initial_terms = hub.discover_or_spawn_initial(&mut || {
            let id = SurfaceId(next_sid);
            next_sid += 1;
            id
        });
        self.next_surface_id = next_sid;
        self.terminal_hub = Some(hub);

        for provider in initial_terms {
            self.register_provider_window(HostProvider::Terminal(Box::new(provider)), None);
        }

        // Optionally open an initial 3D Repo window right next to the terminals.
        if let Some(repo_dir) = self.opts.repo_dir.clone() {
            if let Err(err) = self.spawn_repo_scene(repo_dir, None) {
                log::warn!("glyph-host: initial 3D Repo scene unavailable: {err}");
            }
        }

        self.drain_wm_effects();
        self.screens.mark_redraw_all();
        self.booted = true;

        for spec in self.opts.launch_apps.clone() {
            if let Err(err) = self.launch_wayland_app(&launch_argv(&spec)) {
                log::warn!("glyph-host: --stage-app {spec:?} failed: {err}");
            }
        }
        Ok(())
    }

    fn launch_wayland_app(&self, argv: &[String]) -> Result<u32, String> {
        let display = self
            .wayland
            .display()
            .ok_or_else(|| "nested Wayland compositor is not running".to_owned())?;
        let runtime_dir = self.wayland.runtime_dir();
        let pid = spawn_wayland_app_with_runtime(argv, display, runtime_dir.as_deref())?;
        log::info!("glyph-host: launched {argv:?} (pid {pid}) on WAYLAND_DISPLAY={display}");
        Ok(pid)
    }

    fn spawn_remote_tty_window(
        &mut self,
        host: &str,
        command: Option<Vec<String>>,
        title: Option<String>,
    ) -> Result<(WindowId, SurfaceId), String> {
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
                host,
                command,
                title,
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

    fn list_ports(&self) -> serde_json::Value {
        serde_json::json!({
            "control_socket": self.opts.control_socket.as_ref().map(|p| p.display().to_string()),
            "surface_socket": self
                .frame_ring
                .as_ref()
                .map(|r| r.socket_path().display().to_string()),
            "wayland_display": self.wayland.display(),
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
                        log::warn!("glyph-host: no workspace for wayland toplevel {key:?}");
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

    fn upload_provider_pixels(&mut self) -> bool {
        let (Some(gpu), Some(compositor)) = (self.gpu.as_ref(), self.compositor.as_mut()) else {
            return false;
        };
        let mut uploaded = false;
        for provider in self.providers.values_mut() {
            uploaded |= provider.upload_pixels(gpu, compositor);
        }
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
                self.dispatch_host_key_command(event_loop, output_id, cmd);
            }
            PaletteOutcome::Updated | PaletteOutcome::Closed => {
                self.screens.mark_redraw_all();
            }
            PaletteOutcome::Ignored => {}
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
        Ok(out_id)
    }

    fn install_output_hud_layers(&mut self, output_id: OutputId) {
        let bar_surface = self.alloc_surface_id();
        let minimap_surface = self.alloc_surface_id();

        let before = self.wm.layers.len();
        self.wm.dispatch(WmAction::AddLayerSurface {
            output: output_id,
            surface: bar_surface,
            layer: LayerZ::Top,
            anchor: LayerAnchor::TOP_BAR,
            size: (0.0, self.theme.bar_height),
            margin: [0.0; 4],
            exclusive_zone: self.theme.bar_height,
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
        let mut status_bar_id = self
            .wm
            .layers
            .values()
            .find(|l| l.output == output_id && l.surface == bar_surface)
            .map(|l| l.id);
        let mut minimap_id = self
            .wm
            .layers
            .values()
            .find(|l| l.output == output_id && l.surface == minimap_surface)
            .map(|l| l.id);

        if self.wm.layers.len() == before || status_bar_id.is_none() || minimap_id.is_none() {
            let bar_id = status_bar_id.unwrap_or_else(|| self.alloc_layer_id());
            let map_id = minimap_id.unwrap_or_else(|| self.alloc_layer_id());
            self.wm.layers.insert(
                bar_id,
                LayerSurface {
                    id: bar_id,
                    surface: bar_surface,
                    output: output_id,
                    layer: LayerZ::Top,
                    anchor: LayerAnchor::TOP_BAR,
                    size: (0.0, self.theme.bar_height),
                    margin: [0.0; 4],
                    exclusive_zone: self.theme.bar_height,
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
                    visible: true,
                },
            );
            self.wm.relayout_all();
            status_bar_id = Some(bar_id);
            minimap_id = Some(map_id);
        }

        self.output_huds.insert(
            output_id,
            OutputHudIds {
                status_bar: status_bar_id.expect("status bar layer id"),
                minimap: minimap_id.expect("minimap layer id"),
            },
        );
    }

    fn register_provider_window(
        &mut self,
        provider: HostProvider,
        workspace: Option<WorkspaceId>,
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
        let win_id = self.wm.open_window(spec)?;
        self.providers.insert(sid, provider);
        if let Some(ctrl) = &self.control_server {
            ctrl.broadcast_event(&WmEvent::WindowOpened {
                window: win_id,
                title: meta.title,
            });
        }
        Some((win_id, sid))
    }

    fn spawn_terminal(
        &mut self,
        title: Option<String>,
        command: Option<Vec<String>>,
    ) -> Result<(WindowId, SurfaceId), String> {
        let mut next_sid = self.next_surface_id;
        let provider = {
            let hub = self
                .terminal_hub
                .as_mut()
                .ok_or_else(|| "terminal hub not initialized".to_owned())?;
            hub.spawn_terminal(
                &mut || {
                    let id = SurfaceId(next_sid);
                    next_sid += 1;
                    id
                },
                title,
                command,
            )?
        };
        self.next_surface_id = next_sid;
        self.register_provider_window(HostProvider::Terminal(Box::new(provider)), None)
            .ok_or_else(|| "no active workspace available to host terminal window".to_owned())
    }

    fn spawn_repo_scene(
        &mut self,
        dir: PathBuf,
        title: Option<String>,
    ) -> Result<(WindowId, SurfaceId), String> {
        let sid = self.alloc_surface_id();
        let tex_id = self.alloc_texture_id();
        let gpu = self
            .gpu
            .as_ref()
            .ok_or_else(|| "GPU context not initialized".to_owned())?;
        let compositor = self
            .compositor
            .as_mut()
            .ok_or_else(|| "StageCompositor not initialized".to_owned())?;
        let scale_factor = self
            .wm
            .seat
            .active_output
            .and_then(|o| self.screens.get(o))
            .map_or(1.0, |s| s.scale_factor);
        let mut provider =
            Scene3DProvider::open_repo(gpu, compositor, sid, tex_id, &dir, title, (800, 600))?;
        provider.set_scale_factor(scale_factor);
        if let Some(win_and_sid) =
            self.register_provider_window(HostProvider::Scene3D(Box::new(provider)), None)
        {
            Ok(win_and_sid)
        } else {
            if let Some(comp) = self.compositor.as_mut() {
                comp.unregister_texture(tex_id);
            }
            Err("no active workspace available to host 3D Repo window".to_owned())
        }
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
    }

    fn dispatch_host_key_command(
        &mut self,
        event_loop: &ActiveEventLoop,
        output_id: OutputId,
        cmd: HostKeyCommand,
    ) {
        match cmd {
            HostKeyCommand::Wm(action) => {
                self.dispatch_wm_action(action);
            }
            HostKeyCommand::SpawnTerminal => {
                if let Err(err) = self.spawn_terminal(None, None) {
                    log::warn!("glyph-host: SpawnTerminal failed: {err}");
                }
            }
            HostKeyCommand::SpawnRepoScene => {
                let dir = self
                    .opts
                    .repo_dir
                    .clone()
                    .or_else(|| std::env::current_dir().ok())
                    .unwrap_or_else(|| PathBuf::from("."));
                if let Err(err) = self.spawn_repo_scene(dir, None) {
                    log::warn!("glyph-host: SpawnRepoScene failed: {err}");
                }
            }
            HostKeyCommand::AddOutputWindow => {
                let size = self.opts.window_size;
                if let Err(err) = self.add_output_window(event_loop, size) {
                    log::warn!("glyph-host: AddOutputWindow failed: {err}");
                }
            }
            HostKeyCommand::ResetCamera => {
                if let Some(screen) = self.screens.get_mut(output_id) {
                    screen.reset_camera();
                }
            }
            HostKeyCommand::TogglePalette => {
                self.palette.toggle();
            }
            HostKeyCommand::LaunchApp(argv) => {
                if let Err(err) = self.launch_wayland_app(&argv) {
                    log::warn!("glyph-host: launching {argv:?} failed: {err}");
                }
            }
        }
        self.drain_wm_effects();
        self.screens.mark_redraw_all();
    }

    fn drain_control_requests(&mut self) {
        let pending = match self.control_server.as_ref() {
            Some(server) => server.drain_requests(),
            None => return,
        };
        if pending.is_empty() {
            return;
        }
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
                item.respond(resp);
                continue;
            }
            let req_id = item.request.id;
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
                    let dir = if path.trim().is_empty() {
                        self.opts
                            .repo_dir
                            .clone()
                            .or_else(|| std::env::current_dir().ok())
                            .unwrap_or_else(|| PathBuf::from("."))
                    } else {
                        PathBuf::from(path)
                    };
                    match self.spawn_repo_scene(dir, title) {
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
                ControlCommand::ListPorts => ControlResponse::ok(req_id, self.list_ports()),
                ControlCommand::SpawnApp { argv, title } => {
                    // Wayland clients name their own toplevels; `title` has no channel to them.
                    if let Some(t) = title {
                        log::debug!("glyph-host: SpawnApp title {t:?} not applied (client-owned)");
                    }
                    match self.launch_wayland_app(&argv) {
                        Ok(pid) => ControlResponse::ok(
                            req_id,
                            serde_json::json!({
                                "pid": pid,
                                "wayland_display": self.wayland.display(),
                            }),
                        ),
                        Err(e) => ControlResponse::err(req_id, e),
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
                _ => ControlResponse::err(req_id, "unsupported control command"),
            };
            item.respond(resp);
        }
        self.drain_wm_effects();
        self.screens.mark_redraw_all();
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

        for sid in unregistered {
            self.forget_port_surface(sid);
            if let Some(mut provider) = self.providers.remove(&sid) {
                provider.flush_outbox(&self.wayland, self.frame_ring.as_ref());
                if let Some(comp) = self.compositor.as_mut() {
                    provider.unregister_gpu(comp);
                }
            }
            if let Some(&win_id) = self.wm.surface_window.get(&sid) {
                self.wm.dispatch(WmAction::CloseWindow(win_id));
            }
        }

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
                    self.pointer_router.clear_window(window);
                    self.window_titlebars.remove(&window);
                    self.forget_port_surface(surface);
                    if let Some(mut provider) = self.providers.remove(&surface) {
                        provider
                            .as_provider_mut()
                            .handle_message(CompositorMessage::CloseRequested { surface });
                        // Deliver the close (and anything queued before it) before dropping.
                        provider.flush_outbox(&self.wayland, self.frame_ring.as_ref());
                        if let Some(comp) = self.compositor.as_mut() {
                            provider.unregister_gpu(comp);
                            comp.forget_window(window);
                        }
                    } else if let Some(comp) = self.compositor.as_mut() {
                        comp.forget_window(window);
                    }
                    if let Some(ctrl) = &self.control_server {
                        ctrl.broadcast_event(&WmEvent::WindowClosed { window });
                    }
                    self.screens.mark_redraw_all();
                }
                WmEffect::FocusChanged { previous, current } => {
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
                    if let Some(screen) = self.screens.get_mut(output) {
                        screen.target_camera.projection = projection;
                    }
                    if let Some(ctrl) = &self.control_server {
                        ctrl.broadcast_event(&WmEvent::ProjectionChanged { output, projection });
                    }
                    self.screens.mark_redraw(output);
                }
                WmEffect::OverviewChanged { output, overview } => {
                    if let Some(screen) = self.screens.get_mut(output) {
                        screen.target_camera.zoom = if overview { 0.55 } else { 1.0 };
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

    fn step_animations(&mut self, dt_secs: f32) -> bool {
        let dt = dt_secs.clamp(0.0, 0.1);
        // `WmState::tick` is the single owner of workspace `view_offset` easing and re-placement.
        let mut animating = self.wm.tick(dt);
        if animating {
            self.drain_wm_effects();
        }

        // Sync each output's target camera to the active workspace's output anchor (never adding
        // `view_offset`, which `WmState` already applies to window poses, and never shifting Y by
        // `bar_height`).
        let output_ids = self.screens.output_ids();
        for out_id in output_ids {
            if let (Some(out), Some(anchor)) = (
                self.wm.outputs.get(&out_id),
                self.wm.active_output_anchor(out_id),
            ) {
                let overview = out.overview;
                let proj = self.wm.projection;
                if let Some(screen) = self.screens.get_mut(out_id) {
                    screen.target_camera.projection = proj;
                    screen.target_camera.zoom = if overview { 0.55 } else { 1.0 };
                    screen.target_camera.target.x = anchor.x + screen.logical_size.0 * 0.5;
                    screen.target_camera.target.y = anchor.y - screen.logical_size.1 * 0.5;
                    screen.target_camera.target.z = anchor.z;
                    if screen.step_camera(dt) {
                        animating = true;
                    }
                }
            }
        }

        animating
    }

    fn render_offscreen_providers(&mut self) -> bool {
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
        &self,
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
        let workspaces_summary: Vec<(u64, String, bool)> = out
            .workspaces
            .iter()
            .filter_map(|ws_id| {
                let ws = self.wm.workspaces.get(ws_id)?;
                Some((ws.id.0, ws.name.clone(), *ws_id == out.active_workspace))
            })
            .collect();

        let status_model = StatusBarModel {
            output_name: out.name.clone(),
            workspaces: workspaces_summary,
            focused_title,
            projection_label,
            overview: out.overview,
            window_count: self.wm.windows.len(),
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
            let dl = if hud_ids.is_some_and(|ids| ids.status_bar == placed.id) {
                build_status_bar(&status_model, placed.rect.width, &self.theme)
            } else if hud_ids.is_some_and(|ids| ids.minimap == placed.id) {
                build_minimap(
                    &minimap_model,
                    (placed.rect.width, placed.rect.height),
                    &self.theme,
                )
            } else {
                UiDrawList::new(placed.rect.width, placed.rect.height)
            };
            built.push((placed.id, placed.rect, dl));
        }

        // Command palette: topmost overlay, centered on the active output.
        let active_output = self
            .wm
            .seat
            .active_output
            .or_else(|| self.screens.output_ids().first().copied());
        if self.palette.is_open() && active_output == Some(output_id) {
            let rect = palette_rect(out.logical_size);
            let dl = build_palette(
                &self.palette.model(),
                (rect.width, rect.height),
                &self.theme,
            );
            built.push((self.palette_layer, rect, dl));
        }
        built
    }

    fn render_output(&mut self, output_id: OutputId) {
        if self.screens.get(output_id).is_some_and(|s| {
            let sz = s.window.inner_size();
            sz.width == 0 || sz.height == 0
        }) {
            return;
        }
        let built_huds = self.build_hud_for_output(output_id);
        let hit_regions: Vec<HudHitRegion> = built_huds
            .iter()
            .map(|(layer_id, rect, dl)| HudHitRegion {
                layer_id: *layer_id,
                rect: *rect,
                draw_list: dl.clone(),
            })
            .collect();
        self.hud_hit_regions.insert(output_id, hit_regions);

        let (Some(gpu), Some(compositor)) = (self.gpu.as_ref(), self.compositor.as_mut()) else {
            return;
        };
        let Some(out) = self.wm.outputs.get(&output_id) else {
            return;
        };

        // Collect visible windows for this output.
        let ws_ids: Vec<WorkspaceId> =
            if out.overview || self.wm.projection == CameraProjection::Perspective {
                out.workspaces.clone()
            } else {
                vec![out.active_workspace]
            };

        struct PreparedWindow {
            id: WindowId,
            transform: glyph_wm::Transform3D,
            bounds: glyph_wm::Bounds3D,
            clip: Option<glyph_wm::ClipBox>,
            focused: bool,
            urgent: bool,
            fullscreen: bool,
            opacity: f32,
            title_bar: UiDrawList,
            screen: Option<(Arc<Screen>, (f32, f32))>,
            texture: Option<glyph_port::ExternalTextureDesc>,
            label: String,
        }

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
                let title_model = TitleBarModel {
                    window_id: win.id.0,
                    title: win.title.clone(),
                    app_id: win.app_id.clone(),
                    focused: win.flags.focused,
                    urgent: win.flags.urgent,
                    tabs,
                };
                let title_bar = build_title_bar(&title_model, win.bounds.width, &self.theme);
                self.window_titlebars.insert(win.id, title_bar.clone());
                let (screen, texture) = match self.providers.get(&win.surface) {
                    Some(slot) => {
                        let s = slot.as_provider().cell_screen().zip(slot.cell_size());
                        let t = slot.as_provider().external_texture();
                        (s, t)
                    }
                    None => (None, None),
                };
                prepared.push(PreparedWindow {
                    id: win.id,
                    transform: win.pose,
                    bounds: win.bounds,
                    clip: win.clip,
                    focused: win.flags.focused,
                    urgent: win.flags.urgent,
                    fullscreen: win.flags.fullscreen,
                    opacity: win.opacity,
                    title_bar,
                    screen,
                    texture,
                    label: win.title.clone(),
                });
            }
        }

        let window_draws: Vec<WindowDraw<'_>> = prepared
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
                    }
                } else {
                    WindowContent::Placeholder {
                        color: self.theme.bg_panel.0,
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
                    opacity: pw.opacity,
                    title_bar: (!pw.fullscreen).then_some(&pw.title_bar),
                    content,
                }
            })
            .collect();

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
        let compose_frame = ComposeFrame {
            output_id,
            camera: screen.camera,
            clear_color: CLEAR_COLOR,
            windows: &window_draws,
            hud_layers: &hud_draws,
            drag_hint: None,
        };

        compositor.render(gpu, target, &compose_frame);
        gpu.queue.present(frame_tex);
        screen.needs_redraw = false;

        // Pace nested Wayland clients at display refresh: complete their frame callbacks.
        if self.wayland.is_active() {
            let now_ms = self.wayland.now_ms();
            let drawn: Vec<WindowId> = prepared.iter().map(|pw| pw.id).collect();
            for win_id in drawn {
                let Some(sid) = self.wm.windows.get(&win_id).map(|w| w.surface) else {
                    continue;
                };
                if let Some(HostProvider::Wayland(w)) = self.providers.get_mut(&sid) {
                    w.frame_done(now_ms);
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
        if self.pending_add_output {
            self.pending_add_output = false;
            let size = self.opts.window_size;
            if let Err(err) = self.add_output_window(event_loop, size) {
                log::warn!("glyph-host: failed opening output window: {err}");
            }
        }

        let now = Instant::now();
        let dt = now
            .duration_since(self.last_tick)
            .as_secs_f32()
            .clamp(0.0, 0.1);
        self.last_tick = now;

        reap_spawned_wayland_apps();
        self.drain_control_requests();
        let wayland_events = self.drain_wayland_events();
        let ring_events = self.drain_frame_ring_events();
        let mut wayland_frame_requested = false;
        for provider in self.providers.values_mut() {
            if let HostProvider::Wayland(w) = provider {
                wayland_frame_requested |= w.take_frame_requested();
            }
        }
        let providers_dirty =
            self.poll_providers(dt) || wayland_events || ring_events || wayland_frame_requested;
        self.drain_wm_effects();
        let animating = self.step_animations(dt);
        self.flush_provider_outboxes();
        let offscreen_rendered = self.render_offscreen_providers();
        let pixels_uploaded = self.upload_provider_pixels();
        let any_provider_animating = self.providers.values().any(HostProvider::is_animating);

        if providers_dirty
            || animating
            || offscreen_rendered
            || pixels_uploaded
            || any_provider_animating
        {
            self.screens.mark_redraw_all();
        }

        if animating || any_provider_animating {
            event_loop.set_control_flow(ControlFlow::Poll);
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }
}

impl ApplicationHandler<HostUserEvent> for StageApp {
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

    fn user_event(&mut self, event_loop: &ActiveEventLoop, _event: HostUserEvent) {
        self.tick_and_schedule(event_loop);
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

        match event {
            WindowEvent::CloseRequested => {
                if let Some(closed_out) = self.screens.close_window(window_id) {
                    self.hud_hit_regions.remove(&closed_out);
                    self.output_huds.remove(&closed_out);
                    if self.alt_orbit_drag.is_some_and(|(o, _)| o == closed_out) {
                        self.alt_orbit_drag = None;
                    }
                    self.wm.dispatch(WmAction::RemoveOutput(closed_out));
                    self.drain_wm_effects();
                }
                self.cursor_pos.remove(&window_id);
                if self.screens.is_empty() {
                    event_loop.exit();
                }
            }
            WindowEvent::Focused(true) => {
                self.wm.seat.active_output = Some(output_id);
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
                self.modifiers = ModifiersState::empty();
                self.swallowed_keys.clear();
                self.alt_orbit_drag = None;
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
                                scale: 1,
                            });
                        self.wm.dispatch(WmAction::ResizeOutput {
                            output: out_id,
                            logical_size,
                            scale_factor: scale,
                        });
                        for provider in self.providers.values_mut() {
                            provider.set_scale_factor(scale);
                        }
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
                        for provider in self.providers.values_mut() {
                            provider.set_scale_factor(scale);
                        }
                        self.drain_wm_effects();
                    }
                }
            }
            WindowEvent::ModifiersChanged(new_mods) => {
                self.modifiers = new_mods.state();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let mods = modifiers_from_winit(self.modifiers);
                let pressed = event.state == ElementState::Pressed;
                let code = match event.physical_key {
                    PhysicalKey::Code(c) => Some(c),
                    PhysicalKey::Unidentified(_) => None,
                };
                if !pressed && code.is_some_and(|c| self.swallowed_keys.remove(&c)) {
                    return;
                }
                if pressed {
                    if let Some(c) = code {
                        if let Some(cmd) = match_wm_keybind(c, mods, self.opts.wm_mod) {
                            self.swallowed_keys.insert(c);
                            // Release any modifiers/keys held in the Wayland seat before a WM chord
                            // runs so switching focus or opening the palette never latches Ctrl/Alt.
                            self.wayland.release_all_keys();
                            self.dispatch_host_key_command(event_loop, output_id, cmd);
                            return;
                        }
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

                if self.palette.is_open() {
                    return;
                }

                if let Some((drag_out, prev_pt)) = self.alt_orbit_drag {
                    if drag_out == output_id {
                        let delta = logical_pt - prev_pt;
                        self.alt_orbit_drag = Some((output_id, logical_pt));
                        if let Some(scr) = self.screens.get_mut(output_id) {
                            apply_alt_orbit_drag(&mut scr.target_camera, delta);
                            scr.needs_redraw = true;
                            scr.window.request_redraw();
                        }
                        if self.wm.projection != CameraProjection::Perspective {
                            self.wm
                                .dispatch(WmAction::SetProjection(CameraProjection::Perspective));
                            self.drain_wm_effects();
                        }
                        return;
                    }
                }

                let hud = self
                    .hud_hit_regions
                    .get(&output_id)
                    .cloned()
                    .unwrap_or_default();
                let res = self.pointer_router.route_motion(
                    output_id,
                    logical_pt,
                    viewport,
                    &camera,
                    &self.wm,
                    &hud,
                    self.theme.titlebar_height,
                );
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
                let logical_pt = self
                    .cursor_pos
                    .get(&window_id)
                    .copied()
                    .unwrap_or(Vec2::ZERO);

                if self.palette.is_open() {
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

                let res = self.pointer_router.route_button(
                    output_id,
                    logical_pt,
                    viewport,
                    &camera,
                    &self.wm,
                    &hud,
                    &self.window_titlebars,
                    self.theme.titlebar_height,
                    btn,
                    pressed,
                );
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

                // Alt+scroll zooms perspective distance smoothly.
                if self.modifiers.alt_key() {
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

                if let Some(ev) = self.pointer_router.route_scroll(
                    output_id,
                    logical_pt,
                    viewport,
                    &camera,
                    &self.wm,
                    &hud,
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

/// Launch the `glyph-host` multi-output winit + wgpu event loop.
pub fn run_stage_app(opts: StageOptions) -> Result<(), String> {
    let event_loop = EventLoop::<HostUserEvent>::with_user_event()
        .build()
        .map_err(|e| format!("failed creating winit event loop: {e}"))?;
    let proxy = event_loop.create_proxy();
    let mut app = StageApp::new(opts, proxy);
    event_loop
        .run_app(&mut app)
        .map_err(|e| format!("winit event loop error: {e}"))?;
    if let Some(err) = app.boot_error {
        return Err(err);
    }
    Ok(())
}
