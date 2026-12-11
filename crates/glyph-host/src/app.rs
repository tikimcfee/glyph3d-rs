//! `winit::application::ApplicationHandler` driving `WmState`, live `TerminalProvider`s,
//! live 3D `Scene3DProvider`s, native `glyph-ui` HUD layer surfaces, Unix-socket `ControlPort`,
//! smooth camera/strip interpolation, and multi-output `StageCompositor::render`.

use std::collections::HashMap;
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
    build_minimap, build_status_bar, build_title_bar, MinimapModel, MinimapWindow,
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
use winit::keyboard::{ModifiersState, PhysicalKey};
use winit::window::WindowId as WinitWindowId;

use crate::control_server::{handle_wm_control, ControlServer};
use crate::input::{
    apply_alt_orbit_drag, key_event_to_surface_input, match_wm_keybind, modifiers_from_winit,
    mouse_button_from_winit, HostKeyCommand, HudHitRegion, PointerRouter,
};
use crate::providers::{HostProvider, Scene3DProvider, TerminalHub};
use crate::screens::{default_camera_for_viewport, ScreenSet};
use crate::StageOptions;

const CLEAR_COLOR: [f32; 4] = [0.05, 0.06, 0.09, 1.0];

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

        // Connect to `g3d-termd` namespace (gracefully falls back offline if not running).
        let wake = self.make_wake_fn();
        let mut hub = TerminalHub::connect(self.opts.termd_ns.clone(), wake);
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
        Ok(())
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

    fn dispatch_host_key_command(
        &mut self,
        event_loop: &ActiveEventLoop,
        output_id: OutputId,
        cmd: HostKeyCommand,
    ) {
        match cmd {
            HostKeyCommand::Wm(action) => {
                self.wm.dispatch(action);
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
            if let Some(mut provider) = self.providers.remove(&sid) {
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
                    if let Some(mut provider) = self.providers.remove(&surface) {
                        provider
                            .as_provider_mut()
                            .handle_message(CompositorMessage::CloseRequested { surface });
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
                    if let Some(prev_win) = previous {
                        if let Some(prev_sid) = self.wm.windows.get(&prev_win).map(|w| w.surface) {
                            if let Some(p) = self.providers.get_mut(&prev_sid) {
                                p.as_provider_mut()
                                    .handle_message(CompositorMessage::Focus {
                                        surface: prev_sid,
                                        focused: false,
                                    });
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

        self.drain_control_requests();
        let providers_dirty = self.poll_providers(dt);
        self.drain_wm_effects();
        let animating = self.step_animations(dt);
        let offscreen_rendered = self.render_offscreen_providers();
        let any_provider_animating = self.providers.values().any(HostProvider::is_animating);

        if providers_dirty || animating || offscreen_rendered || any_provider_animating {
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
                self.alt_orbit_drag = None;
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
                if event.state == ElementState::Pressed {
                    if let PhysicalKey::Code(code) = event.physical_key {
                        if let Some(cmd) = match_wm_keybind(code, mods) {
                            self.dispatch_host_key_command(event_loop, output_id, cmd);
                            return;
                        }
                    }
                }

                // Forward to focused surface provider.
                if let Some(win_id) = self.wm.seat.keyboard_focus {
                    if let Some(surface) = self.wm.windows.get(&win_id).map(|w| w.surface) {
                        let input = key_event_to_surface_input(&event, mods);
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
                    self.wm.dispatch(action);
                }
                self.route_surface_events(res.surface_events);
                self.drain_wm_effects();
                self.screens.mark_redraw(output_id);
            }
            WindowEvent::MouseWheel { delta, .. } => {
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
