//! Boot, restore and shutdown: opening outputs, loading and saving the Stage layout.

use super::*;
use term_session::Target;

use crate::app::terminals::group_key;
use crate::state_store::{
    dedup_and_cap_saved_outputs, physical_monitor_to_logical, validate_restored_window_position,
    MonitorRect, SavedOutputState,
};
use crate::terminal_plan::BootPending;

/// Upper bound on `"output-N"` indices parsed from persisted state so crafted huge values
/// (e.g. `usize::MAX`) never advance `next_output_index` into a saturating loop.
const MAX_PARSED_OUTPUT_INDEX: usize = 1_000_000;
/// Maximum length (Unicode scalar values) of a restored output name shown in OS window titles.
const MAX_OUTPUT_NAME_CHARS: usize = 64;

fn parse_output_index(name: &str) -> Option<usize> {
    name.strip_prefix("output-")?
        .parse::<usize>()
        .ok()
        .filter(|&n| n < MAX_PARSED_OUTPUT_INDEX)
}

/// Sanitize a restored output name for OS window titles and WM output identity: strips control
/// characters, trims whitespace, and caps length at [`MAX_OUTPUT_NAME_CHARS`] scalar values.
pub(super) fn sanitize_output_name(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(MAX_OUTPUT_NAME_CHARS)
        .collect();
    let trimmed = cleaned.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn available_monitor_rects(event_loop: &ActiveEventLoop) -> Vec<MonitorRect> {
    event_loop
        .available_monitors()
        .map(|m| {
            let pos = m.position();
            let size = m.size();
            physical_monitor_to_logical((pos.x, pos.y), (size.width, size.height), m.scale_factor())
        })
        .collect()
}

fn sanitize_saved_dock_config(mut cfg: crate::dock::DockConfig) -> crate::dock::DockConfig {
    if !cfg.width.is_finite() {
        cfg.width = crate::dock::DockConfig::default().width;
    } else {
        cfg.width = cfg
            .width
            .clamp(crate::dock::DOCK_MIN_WIDTH, crate::dock::DOCK_MAX_WIDTH);
    }
    cfg
}

/// Resolve Stage's `ControlPort` socket path from `--stage-socket` and the group name:
/// - `Some("none")` (case-insensitive) disables the control socket (`Ok(None)`),
/// - `Some(path)` binds that explicit path,
/// - `None` binds the per-group default socket (`control-<group>.sock` in the private runtime dir).
pub(crate) fn resolve_control_socket(
    explicit: Option<&Path>,
    group: &str,
) -> Result<Option<PathBuf>, String> {
    match explicit {
        Some(path)
            if path
                .to_str()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("none")) =>
        {
            Ok(None)
        }
        Some(path) => Ok(Some(path.to_path_buf())),
        None => glyph_port::frame_ring::default_control_socket(group).map(Some),
    }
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

impl StageApp {
    pub(super) fn boot(&mut self, event_loop: &ActiveEventLoop) -> Result<(), String> {
        self.terms.instance_lock = Some(take_instance_lock(&self.opts.termd_ns)?);
        let gpu = pollster::block_on(glyph_gpu::gpu::init(None));
        self.env_profile_enabled = gpu.is_profiler_enabled();
        self.gpu = Some(gpu);

        // Preload persisted state before opening the primary OS window so saved output names,
        // sizes, and monitor-validated positions take effect cleanly on startup.
        let mut preloaded_state = self.load_persisted_state_for_boot();
        if let Some(saved) = preloaded_state.as_mut() {
            saved.read_groups();
        }
        let monitors = available_monitor_rects(event_loop);
        let saved_outputs = preloaded_state
            .as_ref()
            .map(|s| dedup_and_cap_saved_outputs(&s.outputs))
            .unwrap_or_default();

        let (initial_size, primary_out) =
            self.open_primary_output(event_loop, saved_outputs.first(), &monitors)?;

        self.bind_control_server();
        self.bind_surface_port();
        self.start_wayland(initial_size, primary_out);
        self.start_fleet_bridge();
        self.init_palette_and_clipboard(event_loop);
        self.start_watchers();
        self.wm
            .set_titlebar_height(self.live_config.theme.titlebar_height);
        self.sync_text_render_config();
        self.sync_macos_option_as_alt();

        // After `start_watchers` has loaded `stage.json` defaults, open persisted secondary OS
        // windows with their saved names, sizes, and monitor-validated logical positions. Saved
        // per-output dock overrides, tabs, and folds are applied once inside
        // `apply_persisted_state` after `wm.restore_snapshot` so boot never double-applies them.
        if preloaded_state.is_some() {
            for sec_saved in saved_outputs.iter().skip(1) {
                let sec_size = (
                    sec_saved.logical_size.0.max(320),
                    sec_saved.logical_size.1.max(240),
                );
                let sec_pos = sec_saved
                    .outer_position
                    .and_then(|pos| validate_restored_window_position(pos, sec_size, &monitors));
                let sec_name = sanitize_output_name(&sec_saved.name);
                if let Err(err) =
                    self.add_output_window_with_spec(event_loop, sec_name, sec_size, sec_pos)
                {
                    log::warn!(
                        "glyph-host: failed restoring secondary output '{}': {err}",
                        sec_saved.name
                    );
                }
            }
            self.advance_next_output_index();
        }

        self.reopen_saved_terminals(preloaded_state.as_ref());
        self.open_initial_repo_scene();

        // Restore persisted workspaces, strip columns, tabs, floating rects, and projection.
        if let Some(saved) = preloaded_state {
            self.apply_persisted_state(primary_out, saved);
        }
        self.animator.snap_all(&self.wm);
        self.autosave.mark_saved();

        self.drain_wm_effects();
        self.sync_dock_layers_all();
        let live_outputs: Vec<OutputId> = self.wm.outputs.keys().copied().collect();
        for out_id in live_outputs {
            self.sync_and_snap_camera(out_id);
        }
        self.screens.mark_redraw_all();
        self.booted = true;

        self.launch_initial_apps();
        Ok(())
    }

    /// The primary OS output window, and the StageCompositor on its format.
    fn open_primary_output(
        &mut self,
        event_loop: &ActiveEventLoop,
        primary_saved: Option<&SavedOutputState>,
        monitors: &[MonitorRect],
    ) -> Result<((u32, u32), OutputId), String> {
        let (initial_size, primary_name, primary_pos) = match primary_saved {
            Some(saved) => {
                let size = (saved.logical_size.0.max(320), saved.logical_size.1.max(240));
                let pos = saved
                    .outer_position
                    .and_then(|p| validate_restored_window_position(p, size, monitors));
                let name = sanitize_output_name(&saved.name);
                (size, name, pos)
            }
            None => (
                (
                    self.opts.window_size.0.max(320),
                    self.opts.window_size.1.max(240),
                ),
                None,
                None,
            ),
        };
        let primary_out =
            self.add_output_window_with_spec(event_loop, primary_name, initial_size, primary_pos)?;

        let format = self
            .screens
            .preferred_format()
            .unwrap_or(wgpu::TextureFormat::Bgra8UnormSrgb);
        let gpu_ref = self.gpu.as_ref().ok_or("GPU context missing after init")?;
        let compositor = StageCompositor::new(gpu_ref, format);
        let shared_pipelines = Arc::clone(compositor.shared_pipelines());
        let shared_atlas = Arc::clone(compositor.shared_atlas());
        self.shared_pipelines = Some(shared_pipelines);
        self.shared_atlas = Some(shared_atlas);
        self.compositor = Some(compositor);

        if self.opts.initial_perspective {
            self.wm
                .dispatch(WmAction::SetProjection(CameraProjection::Perspective));
            if let Some(screen) = self.screens.get_mut(primary_out) {
                screen.camera.projection = CameraProjection::Perspective;
                screen.target_camera.projection = CameraProjection::Perspective;
            }
        }
        Ok((initial_size, primary_out))
    }

    pub(super) fn bind_control_server(&mut self) {
        let resolved =
            resolve_control_socket(self.opts.control_socket.as_deref(), &self.opts.termd_ns);
        match resolved {
            Ok(Some(sock_path)) => {
                let wake = self.make_wake_fn();
                match ControlServer::bind(&sock_path, wake) {
                    Ok(server) => {
                        let bound = server.socket_path().to_path_buf();
                        self.launcher.set_control_socket(Some(bound));
                        self.control_server = Some(server);
                    }
                    Err(err) => {
                        self.launcher.set_control_socket(None);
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
            Ok(None) => {
                self.launcher.set_control_socket(None);
                tracing::info!(
                    target: "glyph_host::control",
                    "control server disabled (--stage-socket none)"
                );
            }
            Err(err) => {
                self.launcher.set_control_socket(None);
                tracing::error!(
                    target: "glyph_host::control",
                    error = %err,
                    "failed resolving default control socket"
                );
                self.diagnostics.record(
                    "error",
                    "control",
                    format!("default control socket unavailable: {err}"),
                );
            }
        }
        self.sync_terminal_env();
    }

    /// Synchronize the environment injected into Stage-spawned local terminals (`WAYLAND_DISPLAY`
    /// when nested Wayland is active, `GLYPH_STAGE_SOCKET` when `ControlPort` is bound, and
    /// `GLYPH_STAGE_SURFACE_SOCKET` when `SurfacePort` is bound).
    pub(super) fn sync_terminal_env(&mut self) {
        let display = self.wayland.display();
        let runtime_dir = self.wayland.runtime_dir();
        let control_sock = self.control_server.as_ref().map(ControlServer::socket_path);
        let surface_sock = self.frame_ring.as_ref().map(FrameRingManager::socket_path);
        self.terms.spawner.set_env(stage_terminal_env(
            display,
            runtime_dir.as_deref(),
            control_sock,
            surface_sock,
        ));
    }

    /// The out-of-process SHM/GPU `SurfacePort` (`--stage-surface-socket`, `none` disables).
    pub(super) fn bind_surface_port(&mut self) {
        match resolve_surface_socket(self.opts.surface_socket.as_deref(), &self.opts.termd_ns) {
            Ok(Some(surface_sock)) => {
                match FrameRingManager::bind(surface_sock, self.make_wake_fn()) {
                    Ok(ring) => {
                        let bound = ring.socket_path().to_path_buf();
                        self.launcher.set_surface_socket(Some(bound));
                        self.frame_ring = Some(ring);
                    }
                    Err(err) => {
                        self.launcher.set_surface_socket(None);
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
            }
            Ok(None) => {
                self.launcher.set_surface_socket(None);
                tracing::info!(
                    target: "glyph_host::surface_port",
                    "SurfacePort disabled (--stage-surface-socket none)"
                );
            }
            Err(err) => {
                self.launcher.set_surface_socket(None);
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
        self.sync_terminal_env();
    }

    /// The nested Wayland compositor; starts before terminals so they inherit its display.
    fn start_wayland(&mut self, initial_size: (u32, u32), primary_out: OutputId) {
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
    }

    fn start_fleet_bridge(&mut self) {
        let fleet_dirty = Arc::clone(&self.fleet_dirty);
        let fleet_wake = self.make_wake_fn();
        self.fleet = FleetBridge::start(Arc::new(move || {
            fleet_dirty.store(true, Ordering::Release);
            fleet_wake();
        }));
    }

    fn init_palette_and_clipboard(&mut self, event_loop: &ActiveEventLoop) {
        self.palette =
            CommandPalette::new_with_dmabuf(self.opts.wm_mod, self.wayland.dmabuf_enabled());
        self.palette.refresh_shortcuts(&self.keybinds);
        let cb = HostClipboard::new(event_loop.owned_display_handle(), self.make_wake_fn());
        cb.request_host_sync();
        self.clipboard = Some(cb);
        self.palette_layer = self.alloc_layer_id();
        self.context_menu_layer = self.alloc_layer_id();
        self.perf_hud_layer = self.alloc_layer_id();
        self.empty_viewport_layer = self.alloc_layer_id();
        self.settings_layer = self.alloc_layer_id();
        self.guide_layer = self.alloc_layer_id();
        self.viewer_layer = self.alloc_layer_id();
        self.spawn_modal_layer = self.alloc_layer_id();
    }

    /// Zero-timer file watchers for `--stage-shader-dir` and live config. The config path
    /// (`--stage-config`, else the default) is watched whether or not the file exists yet, so
    /// one a first Save or an edit creates loads like any other.
    pub(super) fn start_watchers(&mut self) {
        if let (Some(base), Some(isolated_cfg)) = (&self.isolated_config_seed, &self.config_path) {
            match super::config::seed_isolated_config_if_missing(base, isolated_cfg) {
                Ok(true) => log::info!(
                    "glyph-host: seeded isolated stage config {} from {}",
                    isolated_cfg.display(),
                    base.display()
                ),
                Ok(false) => {}
                Err(err) => log::warn!("glyph-host: {err}"),
            }
        }
        self.watchers = StageWatchers::start(
            self.opts.shader_dir.clone(),
            self.config_path.clone(),
            self.make_wake_fn(),
        );
        if let Some(initial_cfg) = self
            .watchers
            .config
            .as_ref()
            .and_then(|w| w.initial_contents())
        {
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
        self.load_initial_ui_plugin();
    }

    /// Persisted state decides which terminals reopen; detached ones stay under HIDDEN.
    /// Saved local terminals reopen as waiting windows (so the layout restore finds them); the
    /// local namespace's first answer decides the rest (`terminal_plan`).
    fn reopen_saved_terminals(&mut self, preloaded_state: Option<&StageStateFile>) {
        self.sync_terminal_env();
        let (saved_termd_ids, saved_elsewhere) = match preloaded_state {
            Some(saved) => {
                let (ids, elsewhere) = self.open_saved_terminal_windows(saved);
                (Some(ids), elsewhere)
            }
            None => (None, false),
        };
        let has_saved_local = saved_termd_ids.as_ref().is_some_and(|s| !s.is_empty());
        self.terms.boot = Some(BootPending {
            saved: saved_termd_ids,
            shell_decided: false,
            saved_elsewhere,
        });
        let local = self.terms.local.clone();
        if has_saved_local {
            self.terms.dir.watch_and_start(&local);
        } else {
            self.terms.dir.watch(&local);
        }
        self.terms.dir.watch_local_groups(None);
    }

    /// Open waiting windows for persisted terminal bindings, returning `(saved_local_ids,
    /// saved_elsewhere)` for windows that actually opened. Any saved local binding whose waiting
    /// window failed to open at boot is omitted from `saved_local_ids` (and dropped from
    /// `known_local`) so [`crate::terminal_plan::plan`] can recover by emitting `Step::Open` once
    /// the daemon answers, while a window that opened at boot and was later closed by the user
    /// stays in `saved_local_ids` and stays closed.
    fn open_saved_terminal_windows(&mut self, saved: &StageStateFile) -> (HashSet<String>, bool) {
        let local = self.terms.local.clone();
        // Restore saved per-pane font sizes BEFORE opening saved terminal windows so every
        // restored terminal starts with its saved `(cw, ch)` and `SizeConstraints`.
        self.restore_pane_font_sizes(&saved.pane_font_sizes);
        // The ids the file saw are its own namespace's.
        if saved.namespace == self.opts.termd_ns {
            self.terms.known_local = saved
                .known_terminals
                .as_ref()
                .map(|ids| ids.iter().cloned().collect());
        }
        let mut saved_local_ids: HashSet<String> = HashSet::new();
        let mut failed_home_ids: Vec<String> = Vec::new();
        let mut saved_elsewhere = false;
        for binding in &saved.bindings {
            if let WindowBindingKind::Terminal {
                termd_id,
                title,
                ns: Some(ns),
                host,
            } = &binding.kind
            {
                let (target, is_home, why) = if let Some(remote_host) = host {
                    let Some(sock) = resolve_bus_stream_socket(self.fleet.stream_socket()) else {
                        log::warn!(
                            "glyph-host: skipping restored remote terminal {remote_host}/{ns}/{termd_id}: no bus stream.sock found"
                        );
                        continue;
                    };
                    let target = Target::bus_stream(sock, remote_host, ns);
                    self.terms.dir.watch(&target);
                    (target, false, format!("dialing {remote_host}/{ns}"))
                } else if *ns == self.opts.termd_ns {
                    (local.clone(), true, "connecting to g3d-termd".to_owned())
                } else {
                    let target = Target::namespace(ns.as_str());
                    self.terms.dir.watch_and_start(&target);
                    (target, false, "connecting to g3d-termd".to_owned())
                };
                if self
                    .open_terminal_window(
                        target,
                        termd_id.clone(),
                        Some(title.clone()),
                        &why,
                        SplitPlacement::Default,
                        is_home,
                    )
                    .is_some()
                {
                    if is_home {
                        saved_local_ids.insert(termd_id.clone());
                    } else {
                        saved_elsewhere = true;
                    }
                } else {
                    log::warn!(
                        "glyph-host: failed opening waiting window for saved terminal {ns}/{termd_id}"
                    );
                    if is_home {
                        failed_home_ids.push(termd_id.clone());
                    }
                }
            }
        }
        if let Some(known) = self.terms.known_local.as_mut() {
            for id in failed_home_ids {
                if !saved_local_ids.contains(&id) {
                    known.remove(&id);
                }
            }
        }
        (saved_local_ids, saved_elsewhere)
    }

    /// An initial 3D Repo window right next to the terminals.
    fn open_initial_repo_scene(&mut self) {
        if let Some(repo_dir) = self.opts.repo_dir.clone() {
            if let Err(err) = self.spawn_repo_scene(repo_dir, None) {
                log::warn!("glyph-host: initial 3D Repo scene unavailable: {err}");
            }
        }
    }

    fn launch_initial_apps(&mut self) {
        for spec in self.opts.launch_apps.clone() {
            if let Err(err) = self.launch_wayland_app(&launch_argv(&spec)) {
                log::warn!("glyph-host: --stage-app {spec:?} failed: {err}");
            }
        }
    }

    pub(super) fn load_persisted_state_for_boot(&mut self) -> Option<StageStateFile> {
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
                self.record_diagnostic_error(
                    "state",
                    "LAYOUT RESET",
                    format!(
                        "saved layout {} was corrupt and set aside{}",
                        path.display(),
                        if self.persist_disabled {
                            "; layout saving is off"
                        } else {
                            ""
                        }
                    ),
                );
                None
            }
            Err(LoadStateError::UnsupportedVersion { found, path }) => {
                log::warn!(
                    "glyph-host: state file {} uses unsupported version {found}; disabling autosave so it is not overwritten",
                    path.display()
                );
                self.persist_disabled = true;
                self.record_diagnostic_error(
                    "state",
                    "LAYOUT NOT SAVED",
                    format!("saved layout {} is from a newer Stage (version {found}); layout saving is off", path.display()),
                );
                None
            }
            Err(LoadStateError::Io { path, detail }) => {
                log::warn!(
                    "glyph-host: could not read state file {} ({detail}); disabling autosave so it is not overwritten",
                    path.display()
                );
                self.persist_disabled = true;
                self.record_diagnostic_error(
                    "state",
                    "LAYOUT NOT SAVED",
                    format!(
                        "cannot read saved layout {} ({detail}); layout saving is off",
                        path.display()
                    ),
                );
                None
            }
        }
    }

    /// Load sanitized per-pane font-size overrides from persisted state into `self.pane_font_sizes`
    /// and apply them onto `viewer`, `guide`, and any currently open terminal panes. Any persisted
    /// entry matching the current global default is treated as `None` cleanly so Settings changes
    /// keep scaling panes that aren't explicitly pinned to a non-default size.
    pub(super) fn restore_pane_font_sizes(&mut self, saved: &BTreeMap<String, f32>) {
        self.pane_font_sizes.clear();
        let theme_font_px = self.live_config.theme.font_px;
        let term_default_px = self
            .live_config
            .terminal
            .cell_height
            .clamp(
                crate::providers::terminal::MIN_TERMINAL_CELL_HEIGHT,
                crate::providers::terminal::MAX_TERMINAL_CELL_HEIGHT,
            )
            .round();
        let viewer_default_px = self.viewer.default_font_px(theme_font_px).round();
        let guide_default_px = self.guide.default_font_px(theme_font_px).round();
        for (key, &raw_px) in saved {
            if !raw_px.is_finite() || raw_px <= 0.0 {
                continue;
            }
            if key.starts_with("term:") {
                let clamped = raw_px
                    .clamp(
                        crate::providers::terminal::MIN_TERMINAL_CELL_HEIGHT,
                        crate::providers::terminal::MAX_TERMINAL_CELL_HEIGHT,
                    )
                    .round();
                if (clamped - term_default_px).abs() >= 0.01 {
                    self.pane_font_sizes.insert(key.clone(), clamped);
                }
            } else {
                let clamped = raw_px
                    .clamp(glyph_ui::CONTENT_MIN_FONT_PX, glyph_ui::CONTENT_MAX_FONT_PX)
                    .round();
                let default_px = if key == GUIDE_ZOOM_KEY {
                    guide_default_px
                } else {
                    viewer_default_px
                };
                if (clamped - default_px).abs() >= 0.01 {
                    self.pane_font_sizes.insert(key.clone(), clamped);
                }
            }
        }

        let viewer_override = self.pane_font_sizes.get(VIEWER_ZOOM_KEY).copied();
        let _ = self
            .viewer
            .set_font_px_override(viewer_override, theme_font_px);
        let guide_override = self.pane_font_sizes.get(GUIDE_ZOOM_KEY).copied();
        let _ = self
            .guide
            .set_font_px_override(guide_override, theme_font_px);

        let aspect = self.compositor_font_aspect();
        for (&sid, provider) in &mut self.providers {
            if let HostProvider::Terminal(term) = provider {
                term.set_font_aspect(aspect);
                let key = terminals::term_zoom_key(term.target(), term.id());
                let saved_px = self.pane_font_sizes.get(&key).copied();
                let _ = term.set_font_size_override(saved_px);
                if let Some(&win_id) = self.wm.surface_window.get(&sid) {
                    let fresh_constraints =
                        glyph_port::SurfaceProvider::meta(term.as_ref()).constraints;
                    self.wm.set_window_constraints(win_id, fresh_constraints);
                }
            }
        }
    }

    fn seed_default_dock_folds_from_saved(&mut self, saved: &StageStateFile) {
        self.default_dock_folds = saved.dock_folds.clone();
        self.default_dock_machine_folds = saved.dock_machine_folds.clone();
    }

    fn apply_legacy_primary_dock_folds(
        &mut self,
        output_id: OutputId,
        folds: &BTreeMap<String, bool>,
        machine_folds: &BTreeSet<String>,
    ) {
        if let Some(dock) = self.dock_for_mut(output_id) {
            dock.set_group_folds(folds.clone());
            dock.set_collapsed_machines(machine_folds.clone());
        }
    }

    fn apply_saved_output_dock(
        &mut self,
        output_id: OutputId,
        saved_out: &SavedOutputState,
        is_primary: bool,
        top_folds: &BTreeMap<String, bool>,
        top_machine_folds: &BTreeSet<String>,
    ) {
        if let Some(out_state) = self.outputs.get_mut(&output_id) {
            if let Some(cfg) = &saved_out.dock {
                out_state
                    .dock
                    .set_config(sanitize_saved_dock_config(cfg.clone()));
                out_state.dock_customized = !is_primary;
            } else {
                out_state.dock_customized = false;
            }
            let folds = if is_primary && saved_out.dock_folds.is_empty() {
                top_folds.clone()
            } else {
                saved_out.dock_folds.clone()
            };
            let machine_folds = if is_primary && saved_out.dock_machine_folds.is_empty() {
                top_machine_folds.clone()
            } else {
                saved_out.dock_machine_folds.clone()
            };
            out_state.dock.set_group_folds(folds);
            out_state.dock.set_collapsed_machines(machine_folds);
            let _ = out_state.dock.snap_all_animations();
        }
        self.sync_dock_layer_for_output(output_id);
    }

    fn apply_saved_outputs_dock_overrides(
        &mut self,
        primary_out: OutputId,
        saved: &StageStateFile,
    ) {
        self.seed_default_dock_folds_from_saved(saved);
        let saved_outputs = dedup_and_cap_saved_outputs(&saved.outputs);
        if saved_outputs.is_empty() {
            self.apply_legacy_primary_dock_folds(
                primary_out,
                &saved.dock_folds,
                &saved.dock_machine_folds,
            );
            return;
        }
        let live: Vec<(OutputId, String)> = self
            .wm
            .outputs
            .values()
            .map(|o| (o.id, o.name.clone()))
            .collect();
        let single_live = live.len() == 1;
        for (out_id, out_name) in live {
            let is_primary = out_id == primary_out;
            let matched = saved_outputs
                .iter()
                .find(|s| s.name == out_name)
                .or_else(|| {
                    (is_primary && single_live)
                        .then(|| saved_outputs.first())
                        .flatten()
                });
            if let Some(saved_out) = matched {
                self.apply_saved_output_dock(
                    out_id,
                    saved_out,
                    is_primary,
                    &saved.dock_folds,
                    &saved.dock_machine_folds,
                );
            } else if is_primary {
                self.apply_legacy_primary_dock_folds(
                    out_id,
                    &saved.dock_folds,
                    &saved.dock_machine_folds,
                );
            }
        }
    }

    /// Ensure `self.next_output_index` stays strictly greater than any live `"output-N"` name
    /// (ignoring crafted values `>= MAX_PARSED_OUTPUT_INDEX`).
    pub(super) fn advance_next_output_index(&mut self) {
        for out in self.wm.outputs.values() {
            if let Some(n) = parse_output_index(&out.name) {
                self.next_output_index = self
                    .next_output_index
                    .max(n.saturating_add(1))
                    .min(MAX_PARSED_OUTPUT_INDEX);
            }
        }
    }

    /// Allocate the next non-colliding `"output-N"` name with bounded arithmetic (never looping
    /// infinitely even if a saved state contained crafted large output indices).
    pub(super) fn next_output_name(&mut self) -> String {
        let start = self.next_output_index.clamp(1, MAX_PARSED_OUTPUT_INDEX);
        for idx in start.. {
            let candidate = format!("output-{idx}");
            if !self.wm.outputs.values().any(|o| o.name == candidate) {
                self.next_output_index = idx.saturating_add(1).min(MAX_PARSED_OUTPUT_INDEX);
                return candidate;
            }
        }
        unreachable!("finite live outputs cannot exhaust usize output indices")
    }

    pub(super) fn apply_persisted_state(&mut self, primary_out: OutputId, saved: StageStateFile) {
        self.restore_pane_font_sizes(&saved.pane_font_sizes);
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

        let mut opened_chats: HashSet<(String, Option<String>, String)> = self
            .providers
            .values()
            .filter_map(|p| match p {
                HostProvider::AgentChat(c) => {
                    let b = c.binding();
                    Some((b.agent_name.clone(), b.host.clone(), b.session_id.clone()))
                }
                _ => None,
            })
            .collect();
        let mut restored_chat_count = 0usize;
        for binding in &saved.bindings {
            if restored_chat_count >= crate::app::terminals::agent_chat::MAX_RESTORED_AGENT_CHATS {
                break;
            }
            if let WindowBindingKind::AgentChat {
                agent_name,
                host,
                harness,
                session_id,
                ..
            } = &binding.kind
            {
                if agent_name.trim().is_empty() && session_id.trim().is_empty() {
                    continue;
                }
                let key = (agent_name.clone(), host.clone(), session_id.clone());
                if !opened_chats.insert(key) {
                    continue;
                }
                let chat_binding = crate::providers::agent_chat::AgentChatBinding {
                    agent_name: agent_name.clone(),
                    host: host.clone(),
                    harness: harness.clone(),
                    session_id: session_id.clone(),
                };
                let (sid, spec) = self.spawn_agent_chat_provider(chat_binding);
                if self.wm.open_window(spec).is_some() {
                    restored_chat_count += 1;
                } else {
                    self.providers.remove(&sid);
                }
            }
        }

        let mut live_terminals = Vec::new();
        let mut live_repos = Vec::new();
        let mut live_chats = Vec::new();
        for (&win_id, win) in &self.wm.windows {
            match self.providers.get(&win.surface) {
                Some(HostProvider::Terminal(t)) => {
                    if let Some((_host, _ns)) = terminal_location(t.target()) {
                        live_terminals.push((win_id, group_key(t.target()), t.id().to_owned()));
                    }
                }
                Some(HostProvider::Scene3D(s)) => {
                    live_repos.push((win_id, s.repo_dir().to_path_buf()));
                }
                Some(HostProvider::AgentChat(c)) => {
                    let b = c.binding();
                    live_chats.push((
                        win_id,
                        b.agent_name.clone(),
                        b.host.clone(),
                        b.session_id.clone(),
                    ));
                }
                _ => {}
            }
        }

        let remap =
            match_restored_windows_with_chats(&saved, &live_terminals, &live_repos, &live_chats);
        let restored = self.wm.restore_snapshot(&saved.wm, &remap);
        self.rebuild_chat_companions_from_wm();
        self.apply_saved_outputs_dock_overrides(primary_out, &saved);
        self.sync_dock_layers_all();
        self.advance_next_output_index();
        if restored {
            if self.opts.initial_perspective {
                self.wm
                    .dispatch(WmAction::SetProjection(CameraProjection::Perspective));
            }
            self.clear_user_orbits();
            let live_outputs: Vec<OutputId> = self.wm.outputs.keys().copied().collect();
            for out_id in live_outputs {
                self.sync_and_snap_camera(out_id);
            }
            log::info!(
                "glyph-host: restored stage layout from {} ({} matched window(s), {} workspace(s), {} output(s))",
                self.state_path.display(),
                remap.len(),
                self.wm.workspaces.len(),
                self.wm.outputs.len(),
            );
        }
        self.palette
            .set_recent_labels(saved.recent_palette_commands);
        self.spawn_modal
            .set_saved_state(saved.recent_spawn_models, saved.last_spawn_choice);
    }

    pub(super) fn build_stage_state(&self) -> StageStateFile {
        let mut bindings = Vec::with_capacity(self.wm.windows.len());
        for (&window_id, win) in &self.wm.windows {
            let kind = match self.providers.get(&win.surface) {
                Some(HostProvider::Terminal(t)) => {
                    if let Some((host, ns)) = terminal_location(t.target()) {
                        WindowBindingKind::Terminal {
                            termd_id: t.id().to_owned(),
                            title: win.title.clone(),
                            ns: Some(ns.to_owned()),
                            host: host.map(str::to_owned),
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
                    title: if s.is_loading() {
                        s.ready_title().to_owned()
                    } else {
                        win.title.clone()
                    },
                },
                Some(HostProvider::AgentChat(c)) => {
                    let b = c.binding();
                    WindowBindingKind::AgentChat {
                        agent_name: b.agent_name.clone(),
                        host: b.host.clone(),
                        harness: b.harness.clone(),
                        session_id: b.session_id.clone(),
                        title: win.title.clone(),
                    }
                }
                _ => WindowBindingKind::Ephemeral {
                    app_id: win.app_id.clone(),
                    title: win.title.clone(),
                },
            };
            bindings.push(WindowBinding { window_id, kind });
        }
        let mut state = StageStateFile::new(&self.opts.termd_ns, self.wm.snapshot(), bindings);
        state.known_terminals = self
            .terms
            .known_local
            .as_ref()
            .map(|ids| ids.iter().cloned().collect());
        let primary_id = self.primary_output_id();
        state.dock_folds = primary_id.and_then(|id| self.dock_for(id)).map_or_else(
            || self.default_dock_folds.clone(),
            |d| d.group_folds().clone(),
        );
        state.dock_machine_folds = primary_id.and_then(|id| self.dock_for(id)).map_or_else(
            || self.default_dock_machine_folds.clone(),
            |d| d.collapsed_machines().clone(),
        );
        state.outputs = self
            .wm
            .outputs
            .values()
            .map(|out| {
                let is_primary = self.is_primary_output(out.id);
                let logical_size = (
                    out.logical_size.0.round().max(320.0) as u32,
                    out.logical_size.1.round().max(240.0) as u32,
                );
                let outer_position = self
                    .screens
                    .get(out.id)
                    .and_then(|s| {
                        let scale = s.window.scale_factor();
                        s.window
                            .outer_position()
                            .ok()
                            .map(|p| p.to_logical::<i32>(scale))
                            .map(|lp| (lp.x, lp.y))
                    })
                    .or_else(|| self.outputs.get(&out.id).and_then(|o| o.outer_position));
                let dock_ctrl = self.dock_for(out.id);
                let dock_cfg = self.dock_config_for(out.id);
                let dock = self
                    .outputs
                    .get(&out.id)
                    .is_some_and(|o| o.dock_customized && !is_primary)
                    .then(|| dock_cfg.clone());
                // Primary's folds mirror into top-level `dock_folds`/`dock_machine_folds` for v1
                // compatibility; secondary outputs store their own fold maps directly.
                let dock_folds = if is_primary {
                    BTreeMap::new()
                } else {
                    dock_ctrl
                        .map(|d| d.group_folds().clone())
                        .unwrap_or_default()
                };
                let dock_machine_folds = if is_primary {
                    BTreeSet::new()
                } else {
                    dock_ctrl
                        .map(|d| d.collapsed_machines().clone())
                        .unwrap_or_default()
                };
                SavedOutputState {
                    name: out.name.clone(),
                    logical_size,
                    outer_position,
                    dock,
                    dock_folds,
                    dock_machine_folds,
                }
            })
            .collect();
        state.recent_palette_commands = self.palette.recent_labels().to_vec();
        state.pane_font_sizes = self.pane_font_sizes.clone();
        state.recent_spawn_models = self.spawn_modal.recent_models().clone();
        state.last_spawn_choice = self.spawn_modal.last_choice().cloned();
        state
    }

    pub(super) fn save_state_now(&mut self) {
        if self.shutting_down || self.persist_disabled || self.wm.outputs.is_empty() {
            return;
        }
        self.write_stage_state();
    }

    pub(super) fn save_state_explicit(&mut self) {
        if self.shutting_down || self.wm.outputs.is_empty() {
            return;
        }
        if self.write_stage_state() {
            self.persist_disabled = false;
        }
    }

    pub(super) fn write_stage_state(&mut self) -> bool {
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
                // Still dirty: the next autosave tries again.
                if !self.shutting_down {
                    self.autosave.mark_dirty(Instant::now());
                }
                false
            }
        }
    }

    pub(super) fn mark_state_dirty(&mut self) {
        if self.booted && !self.shutting_down && !self.persist_disabled {
            self.autosave.mark_dirty(Instant::now());
        }
    }

    pub(super) fn add_output_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        logical_size: (u32, u32),
    ) -> Result<OutputId, String> {
        self.add_output_window_with_spec(event_loop, None, logical_size, None)
    }

    pub(super) fn add_output_window_with_spec(
        &mut self,
        event_loop: &ActiveEventLoop,
        name: Option<String>,
        logical_size: (u32, u32),
        outer_position: Option<(i32, i32)>,
    ) -> Result<OutputId, String> {
        let logical_size = (logical_size.0.max(320), logical_size.1.max(240));
        let out_name = match name.as_deref().and_then(sanitize_output_name) {
            Some(explicit) => {
                if let Some(n) = parse_output_index(&explicit) {
                    self.next_output_index = self
                        .next_output_index
                        .max(n.saturating_add(1))
                        .min(MAX_PARSED_OUTPUT_INDEX);
                }
                explicit
            }
            None => self.next_output_name(),
        };
        let title = format!("glyph-host stage — {out_name}");

        let (out_id, _ws_id) = self.wm.add_output(
            out_name,
            (logical_size.0 as f32, logical_size.1 as f32),
            1.0,
        );

        let mut initial_cam =
            default_camera_for_viewport((logical_size.0 as f32, logical_size.1 as f32));
        initial_cam.projection = self.wm.projection;

        self.screens.set_traffic_light_layout(
            crate::macos_traffic_lights::TrafficLightLayout::for_chrome(
                self.live_config.wm.pad,
                self.live_config.theme.titlebar_height,
            ),
        );

        let gpu_ref = self.gpu.as_ref().ok_or("GPU context not initialized")?;
        let (_win_id, actual_logical, scale_factor, _format) = match self.screens.open_output_at(
            event_loop,
            gpu_ref,
            out_id,
            &title,
            logical_size,
            outer_position,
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
        let initial_pos = self
            .screens
            .get(out_id)
            .and_then(|s| {
                let scale = s.window.scale_factor();
                s.window
                    .outer_position()
                    .ok()
                    .map(|p| p.to_logical::<i32>(scale))
                    .map(|lp| (lp.x, lp.y))
            })
            .or(outer_position);
        if let Some(out_state) = self.outputs.get_mut(&out_id) {
            out_state.outer_position = initial_pos;
        }
        self.sync_and_snap_camera(out_id);
        self.sync_provider_output_state();
        self.mark_state_dirty();
        Ok(out_id)
    }
}

/// The `(host, namespace)` a terminal window's target names: `(None, ns)` for a local group,
/// `(Some(host), ns)` for a remote bus-backed terminal, `None` for a raw explicit socket.
fn terminal_location(target: &Target) -> Option<(Option<&str>, &str)> {
    match target {
        Target::Namespace(ns) | Target::NamespaceIn { ns, .. } => Some((None, ns)),
        Target::BusStream { host, ns, .. } => Some((Some(host), ns)),
        Target::Socket(_) => None,
    }
}

/// One Stage per namespace: an exclusive lock beside the namespace's default state file. The
/// kernel drops it when the process ends, crash included.
pub(super) fn take_instance_lock(namespace: &str) -> Result<local_sock::SocketLock, String> {
    let at = resolve_state_path(None, namespace);
    if let Some(parent) = at.parent().filter(|p| !p.as_os_str().is_empty()) {
        local_sock::ensure_private_dir(parent, "stage state parent")?;
    }
    local_sock::SocketLock::acquire(&at).map_err(|err| match err {
        local_sock::BindError::AlreadyRunning { .. } => format!(
            "another Stage is already running on termd namespace {namespace:?}; \
             start this one on its own namespace with --stage-ns <name>"
        ),
        other => format!("cannot take the Stage lock for namespace {namespace:?}: {other}"),
    })
}

#[cfg(test)]
mod tests {
    use glyph_ui::DockSide;

    use super::*;
    use crate::app::control::tests::{private_dir, test_app};
    use crate::dock::DockConfig;

    fn moved_dock() -> DockConfig {
        DockConfig {
            side: DockSide::Right,
            width: 300.0,
            collapsed: true,
            minimap_visible: false,
            ..DockConfig::default()
        }
    }

    fn read_json(path: &Path) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(path).expect("written")).expect("json")
    }

    /// Discrete dock commits and finished drags surgically patch only `"dock"` in `stage.json`
    /// without writing `state.json`, expanding sparse configs, or leaking unsaved Settings edits;
    /// mid-drag previews and `Escape` reverts perform zero disk writes; a later Settings Save
    /// still succeeds cleanly.
    #[test]
    fn dock_commits_patch_only_stage_json_and_never_leak_unsaved_settings() {
        let dir = private_dir("dock-stage-json-only");
        let config_path = dir.0.join("stage.json");
        let original = br#"{"wm":{"gap":3.0}}"#;
        std::fs::write(&config_path, original).unwrap();
        let mut app = test_app(&dir.0);
        let out = OutputId(1);
        app.install_output_hud_layers(out);
        app.booted = true;
        app.apply_watched_config_text(original, true);

        // Unsaved live Settings tweak (must NOT leak to stage.json on interactive dock commits).
        app.live_config.wm.gap = 12.0;

        let disk_dock = || {
            let doc = read_json(&config_path);
            serde_json::from_value::<DockConfig>(doc["dock"].clone()).expect("stage.json has dock")
        };

        // 1. Discrete toggle commits only `"dock"` to stage.json and does NOT dirty state.json.
        app.dock_for_mut(out).unwrap().toggle_collapsed();
        app.commit_dock_config_for(out);
        assert!(
            !app.autosave.is_dirty(),
            "dock commit must not dirty state.json"
        );
        assert!(disk_dock().collapsed);
        let doc = read_json(&config_path);
        assert_eq!(doc["wm"]["gap"], 3.0, "unsaved live wm.gap must not leak");
        assert!(
            doc.get("theme").is_none(),
            "sparse stage.json must not be expanded with defaults"
        );
        assert!(app.write_stage_state());
        assert!(
            read_json(&app.state_path).get("dock").is_none(),
            "state.json must never store dock"
        );

        app.dock_for_mut(out).unwrap().toggle_collapsed();
        app.dock_for_mut(out).unwrap().toggle_minimap();
        app.commit_dock_config_for(out);
        assert!(!disk_dock().collapsed);
        assert!(!disk_dock().minimap_visible);

        // 2. Mid-drag motion and Escape revert perform ZERO writes to stage.json and never mutate
        //    `live_config.dock`.
        let before_drag = std::fs::read(&config_path).unwrap();
        let viewport = (1440.0, 900.0);
        let dock_rect = Rect2D::new(0.0, 0.0, 240.0, 900.0);
        let at = |x| Vec2::new(x, 400.0);
        let press = app.dock_for_mut(out).unwrap().on_mouse_press(
            out,
            at(238.0),
            viewport,
            Some(dock_rect),
            None,
            glyph_port::MouseButton::Left,
        );
        assert!(press.consumed && app.dock_for(out).unwrap().is_resizing());
        let mv = app
            .dock_for_mut(out)
            .unwrap()
            .on_mouse_move(out, at(338.0), viewport);
        assert!(mv.config_mutated && !mv.config_committed);
        app.sync_dock_layer_for_output(out);
        assert_eq!(app.dock_config_for(out).width, 340.0);
        assert_eq!(
            app.live_config.dock.width, 240.0,
            "mid-drag must not mutate live_config.dock"
        );
        assert_eq!(
            std::fs::read(&config_path).unwrap(),
            before_drag,
            "mid-drag must not write stage.json"
        );
        assert!(app.dock_for_mut(out).unwrap().cancel_drag_revert());
        app.sync_dock_layer_for_output(out);
        assert_eq!(app.dock_config_for(out).width, 240.0);
        assert_eq!(
            std::fs::read(&config_path).unwrap(),
            before_drag,
            "Escape revert must not write stage.json"
        );

        // 3. Completed drag release commits once to stage.json.
        let _ = app.dock_for_mut(out).unwrap().on_mouse_press(
            out,
            at(238.0),
            viewport,
            Some(dock_rect),
            None,
            glyph_port::MouseButton::Left,
        );
        let _ = app
            .dock_for_mut(out)
            .unwrap()
            .on_mouse_move(out, at(338.0), viewport);
        app.sync_dock_layer_for_output(out);
        let rel = app
            .dock_for_mut(out)
            .unwrap()
            .on_mouse_release(glyph_port::MouseButton::Left);
        assert!(rel.consumed && rel.config_committed);
        app.commit_dock_config_for(out);
        assert_eq!(app.live_config.dock.width, 340.0);
        assert_eq!(disk_dock().width, 340.0);
        assert_eq!(read_json(&config_path)["wm"]["gap"], 3.0);

        // 4. Subsequent explicit Settings Save succeeds because config_read stayed in sync.
        let to_save = app.live_config.clone();
        app.apply_live_config_inner(to_save, true, false)
            .expect("Settings Save after dock commit succeeds");
        assert_eq!(read_json(&config_path)["wm"]["gap"], 12.0);
        assert_eq!(disk_dock().width, 340.0);
    }

    /// External edits to `stage.json`'s `"dock"` section hot-reload live into both
    /// `DockController` and `StageLiveConfig` without marking `state.json` dirty.
    #[test]
    fn external_stage_json_dock_edits_hot_reload_live() {
        let dir = private_dir("dock-hot-reload");
        let mut app = test_app(&dir.0);
        let out = OutputId(1);
        app.install_output_hud_layers(out);
        app.booted = true;
        let initial = br#"{"dock":{"side":"left","width":260.0}}"#;
        app.apply_watched_config_text(initial, true);
        assert_eq!(app.dock_config_for(out).width, 260.0);

        let moved = moved_dock();
        let edited = serde_json::json!({
            "dock": moved,
            "wm": { "gap": 5.0 }
        });
        let raw = serde_json::to_vec(&edited).unwrap();
        app.apply_watched_config_text(&raw, false);
        assert_eq!(app.dock_config_for(out), &moved);
        assert_eq!(app.live_config.dock, moved);
        assert_eq!(app.live_config.wm.gap, 5.0);
        assert!(!app.autosave.is_dirty());
    }

    /// When `stage.json` was modified externally (or never loaded), an interactive dock commit
    /// applies live in memory, refuses to overwrite disk, and surfaces a diagnostic `CFG ERR`.
    #[test]
    fn commit_dock_config_refuses_to_overwrite_modified_stage_json_but_applies_live() {
        let dir = private_dir("dock-refuse-overwrite");
        let config_path = dir.0.join("stage.json");
        let original = br#"{"wm":{"gap":3.0}}"#;
        std::fs::write(&config_path, original).unwrap();
        let mut app = test_app(&dir.0);
        let out = OutputId(1);
        app.install_output_hud_layers(out);
        app.booted = true;
        app.apply_watched_config_text(original, true);

        let external = br#"{"wm":{"gap":9.0}}"#;
        std::fs::write(&config_path, external).unwrap();

        app.dock_for_mut(out).unwrap().toggle_collapsed();
        app.commit_dock_config_for(out);
        assert!(app.dock_config_for(out).collapsed);
        assert!(app.live_config.dock.collapsed);
        assert_eq!(
            std::fs::read(&config_path).unwrap(),
            external,
            "external stage.json must not be overwritten"
        );
        let notice = app
            .diagnostics
            .notice()
            .expect("refused dock save must surface diagnostic notice");
        assert_eq!(notice.0, "CFG ERR");
        assert_eq!(
            app.status_bar_notice(),
            Some((
                "CFG ERR".to_owned(),
                crate::metrics::NOTICE_ACTION_ERROR_COLOR
            ))
        );
    }

    /// When no `stage.json` exists yet, an interactive dock commit creates a minimal `{"dock": ...}`
    /// file without self-reloading through the watcher; when `stage.json` has unknown keys from
    /// another version, a dock commit preserves them.
    #[test]
    fn dock_commit_creates_missing_stage_json_and_preserves_unknown_keys() {
        let dir = private_dir("dock-missing-and-unknown");
        let config_path = dir.0.join("stage.json");
        let mut app = test_app(&dir.0);
        let out = OutputId(1);
        app.install_output_hud_layers(out);
        app.booted = true;
        app.start_watchers();
        assert!(!config_path.exists());

        app.dock_for_mut(out).unwrap().toggle_minimap();
        app.commit_dock_config_for(out);
        assert!(config_path.is_file());
        let created = read_json(&config_path);
        assert_eq!(created.as_object().unwrap().len(), 1);
        assert_eq!(created["dock"]["minimap_visible"], false);
        assert!(
            !app.drain_watchers(),
            "record_written must prevent self-reload after dock commit"
        );

        let with_unknown = br#"{"theme":{"bar_height":28.0},"wm":{"gap":4.0}}"#;
        std::fs::write(&config_path, with_unknown).unwrap();
        app.apply_watched_config_text(with_unknown, true);
        assert_eq!(
            app.status_bar_notice(),
            Some((
                "CFG: unknown theme.bar_height".to_owned(),
                crate::metrics::NOTICE_ACTION_WARN_COLOR
            ))
        );
        app.dock_for_mut(out).unwrap().toggle_collapsed();
        app.commit_dock_config_for(out);
        let after = read_json(&config_path);
        assert_eq!(after["theme"]["bar_height"], 28.0);
        assert_eq!(after["wm"]["gap"], 4.0);
        assert_eq!(after["dock"]["collapsed"], true);
        assert_eq!(
            app.status_bar_notice(),
            Some((
                "CFG: unknown theme.bar_height".to_owned(),
                crate::metrics::NOTICE_ACTION_WARN_COLOR
            ))
        );

        // An external edit that causes a refused dock save still surfaces `CFG ERR` over the
        // soft skipped-key notice until dismissed.
        std::fs::write(&config_path, br#"{"wm":{"gap":9.0}}"#).unwrap();
        app.dock_for_mut(out).unwrap().toggle_collapsed();
        app.commit_dock_config_for(out);
        assert_eq!(
            app.status_bar_notice(),
            Some((
                "CFG ERR".to_owned(),
                crate::metrics::NOTICE_ACTION_ERROR_COLOR
            ))
        );
        app.dismiss_transient_notice_on_user_action();
        assert_eq!(
            app.status_bar_notice(),
            Some((
                "CFG: unknown theme.bar_height".to_owned(),
                crate::metrics::NOTICE_ACTION_WARN_COLOR
            ))
        );
    }

    /// A group or machine folded in the dock's list is still folded after a restart. A state file
    /// from before folds were saved starts with the usual ones.
    #[test]
    fn a_groups_fold_survives_a_restart() {
        let dir = private_dir("dock-folds");
        let group_header = |app: &StageApp| {
            app.build_hidden_terminal_entries(Instant::now(), &[])
                .into_iter()
                .find(|e| e.group.is_some())
                .expect("start group header")
        };
        let machine_header = |app: &StageApp| {
            app.build_hidden_terminal_entries(Instant::now(), &[])
                .into_iter()
                .find(|e| e.machine.is_some())
                .expect("local machine header")
        };
        let restarted = || {
            let mut app = test_app(&dir.0);
            app.install_output_hud_layers(OutputId(1));
            let saved = app.load_persisted_state_for_boot().expect("a saved state");
            app.apply_persisted_state(OutputId(1), saved);
            app
        };
        let mut app = test_app(&dir.0);
        app.install_output_hud_layers(OutputId(1));
        app.booted = true;
        let start = group_header(&app);
        assert_eq!(start.group, Some(false), "the start group starts open");
        app.toggle_group_fold(OutputId(1), &start.termd_id);
        assert!(app.autosave.is_dirty());
        assert!(app.write_stage_state());
        assert_eq!(group_header(&restarted()).group, Some(true));

        let local_machine = machine_header(&app);
        assert_eq!(local_machine.machine, Some(false));
        app.dock_for_mut(OutputId(1))
            .unwrap()
            .toggle_machine_collapsed(&local_machine.termd_id);
        assert!(app.write_stage_state());
        assert_eq!(machine_header(&restarted()).machine, Some(true));

        let mut older = read_json(&app.state_path);
        let folds = older.as_object_mut().unwrap().remove("dock_folds");
        let machine_folds = older.as_object_mut().unwrap().remove("dock_machine_folds");
        assert!(folds.is_some(), "the folds are in the state file");
        assert!(
            machine_folds.is_some(),
            "the machine folds are in the state file"
        );
        std::fs::write(&app.state_path, older.to_string()).unwrap();
        let fresh = restarted();
        assert_eq!(machine_header(&fresh).machine, Some(false));
        assert_eq!(group_header(&fresh).group, Some(false));
    }

    #[test]
    fn spawn_modal_choice_and_recent_models_survive_a_restart() {
        let dir = private_dir("spawn-persist");
        let mut app = test_app(&dir.0);
        app.booted = true;
        let roster = crate::fleet_spawn::RosterSnapshot::default();
        app.open_spawn_modal(Some(OutputId(1)), glyph_ui::SpawnMode::Agent, None);
        app.spawn_modal
            .apply_hit_id("spawn:harness:custom", &roster);
        app.spawn_modal.insert_text("codex");
        app.spawn_modal.apply_hit_id("spawn:field:model", &roster);
        app.spawn_modal.clear_active_field();
        app.spawn_modal.insert_text("gpt-5.4");
        app.spawn_modal.apply_hit_id("spawn:effort:high", &roster);
        let outcome = app.spawn_modal.apply_hit_id("spawn:submit", &roster);
        assert!(matches!(
            outcome,
            crate::spawn_modal::SpawnModalOutcome::SubmitAgent(_)
        ));
        app.mark_state_dirty();
        assert!(app.write_stage_state());

        let mut app2 = test_app(&dir.0);
        let saved = app2.load_persisted_state_for_boot().expect("saved state");
        app2.apply_persisted_state(OutputId(1), saved);
        app2.open_spawn_modal(Some(OutputId(1)), glyph_ui::SpawnMode::Agent, None);
        let m = app2.spawn_modal.model(&roster);
        assert!(m.harnesses.iter().any(|h| h.backend == "codex"));
        assert_eq!(m.model_input, "gpt-5.4");
        assert_eq!(m.selected_effort.as_deref(), Some("high"));
        assert!(m.models.iter().any(|c| c.model == "gpt-5.4" && c.is_recent));
    }

    #[test]
    fn remote_bus_stream_terminals_save_and_match_by_host_and_ns() {
        let dir = private_dir("remote-persist");
        let mut app = test_app(&dir.0);
        app.booted = true;
        let sock = dir.0.join("stream.sock");
        let remote = Target::bus_stream(&sock, "peer-box", "agents");
        let (remote_win, _) = app
            .open_terminal_window(
                remote.clone(),
                "agent-worker".to_owned(),
                Some("worker".to_owned()),
                "dialing peer-box/agents",
                SplitPlacement::Default,
                false,
            )
            .expect("open remote terminal");
        assert!(app.write_stage_state());

        let saved = app.load_persisted_state_for_boot().expect("saved state");
        let saved_remote = saved.bindings.iter().find(|b| b.window_id == remote_win);
        assert!(matches!(
            saved_remote.map(|b| &b.kind),
            Some(WindowBindingKind::Terminal {
                termd_id,
                ns: Some(ns),
                host: Some(host),
                ..
            }) if termd_id == "agent-worker" && ns == "agents" && host == "peer-box"
        ));

        // Same terminal ID on a DIFFERENT host must NOT match the saved window.
        let remap_wrong_host = match_restored_windows(
            &saved,
            &[(
                WindowId(77),
                "agents@other-host".to_owned(),
                "agent-worker".to_owned(),
            )],
            &[],
        );
        assert!(!remap_wrong_host.contains_key(&remote_win));

        // Same host + ns + id matches cleanly 1-to-1.
        let remap_ok = match_restored_windows(
            &saved,
            &[(
                WindowId(88),
                "agents@peer-box".to_owned(),
                "agent-worker".to_owned(),
            )],
            &[],
        );
        assert_eq!(remap_ok.get(&remote_win), Some(&WindowId(88)));
    }

    #[test]
    fn failed_boot_waiting_window_is_dropped_from_saved_ids_so_plan_can_recover() {
        let dir = private_dir("boot-open-failure-recovery");
        let wm_snap = WmState::new().snapshot();
        let mut saved = StageStateFile::new(
            "control-test",
            wm_snap,
            vec![
                WindowBinding {
                    window_id: WindowId(1),
                    kind: WindowBindingKind::Terminal {
                        termd_id: "t1".to_owned(),
                        title: "t1".to_owned(),
                        ns: Some("control-test".to_owned()),
                        host: None,
                    },
                },
                WindowBinding {
                    window_id: WindowId(2),
                    kind: WindowBindingKind::Terminal {
                        termd_id: "t2".to_owned(),
                        title: "t2".to_owned(),
                        ns: Some("control-test".to_owned()),
                        host: None,
                    },
                },
            ],
        );
        saved.known_terminals = Some(["t1", "t2", "hid"].into_iter().map(str::to_owned).collect());

        let term_info = |id: &str| -> term_session::TermInfo {
            serde_json::from_value(serde_json::json!({
                "id": id, "handle": 1, "pid": 2, "argv": [], "cwd": "/", "cols": 80, "rows": 24,
                "title": id, "alt": false, "seq": 0, "created_at": 0,
                "subscribers": { "own": 0, "attach": 0, "watch": 0 }
            }))
            .expect("TermInfo")
        };

        // 1. When `open_terminal_window` fails at boot (no active workspace), failed local ids are
        //    dropped from `saved_local_ids` and `known_local` so `plan()` recovers via `Step::Open`
        //    while hidden terminals stay hidden.
        let mut app_fail = test_app(&dir.0);
        app_fail.wm.dispatch(WmAction::RemoveOutput(OutputId(1)));
        let (saved_ids, saved_elsewhere) = app_fail.open_saved_terminal_windows(&saved);
        assert!(saved_ids.is_empty());
        assert!(!saved_elsewhere);
        assert_eq!(
            app_fail.terms.known_local,
            Some(HashSet::from(["hid".to_owned()]))
        );

        let local = app_fail.terms.local.clone();
        let snap = term_session::Snapshot {
            version: 2,
            namespaces: BTreeMap::from([(
                local.clone(),
                term_session::NsState::Live(vec![
                    term_info("t1"),
                    term_info("t2"),
                    term_info("hid"),
                ]),
            )]),
        };
        let mut boot = Some(BootPending {
            saved: Some(saved_ids),
            shell_decided: false,
            saved_elsewhere,
        });
        let steps = crate::terminal_plan::plan(
            &snap,
            &local,
            &[],
            &mut boot,
            app_fail.terms.known_local.as_ref(),
        );
        assert_eq!(
            steps,
            vec![
                crate::terminal_plan::Step::Open {
                    id: "t1".to_owned(),
                    new: true,
                },
                crate::terminal_plan::Step::Open {
                    id: "t2".to_owned(),
                    new: true,
                },
            ]
        );

        // 2. When `open_terminal_window` succeeds at boot and the user intentionally closes `t1`'s
        //    waiting window before the daemon answers, `t1` stays in `saved` and stays closed.
        let mut app_ok = test_app(&dir.0);
        let (saved_ids, saved_elsewhere) = app_ok.open_saved_terminal_windows(&saved);
        assert_eq!(saved_ids, HashSet::from(["t1".to_owned(), "t2".to_owned()]));
        assert!(!saved_elsewhere);

        let t2_sid = app_ok
            .providers
            .iter()
            .find_map(|(&sid, p)| match p {
                HostProvider::Terminal(t) if t.id() == "t2" => Some(sid),
                _ => None,
            })
            .expect("boot waiting window for t2");
        let local_ok = app_ok.terms.local.clone();
        let snap_ok = term_session::Snapshot {
            version: 2,
            namespaces: BTreeMap::from([(
                local_ok.clone(),
                term_session::NsState::Live(vec![
                    term_info("t1"),
                    term_info("t2"),
                    term_info("hid"),
                ]),
            )]),
        };
        let views = [crate::terminal_plan::WindowView {
            surface: t2_sid,
            target: &local_ok,
            id: "t2",
            live: false,
            waiting_why: Some("connecting to g3d-termd"),
            in_flight: false,
            tried_at: None,
            unborn: false,
            live_since: None,
        }];
        let mut boot_ok = Some(BootPending {
            saved: Some(saved_ids),
            shell_decided: false,
            saved_elsewhere,
        });
        let steps_ok = crate::terminal_plan::plan(
            &snap_ok,
            &local_ok,
            &views,
            &mut boot_ok,
            app_ok.terms.known_local.as_ref(),
        );
        assert_eq!(
            steps_ok,
            vec![crate::terminal_plan::Step::Attach { surface: t2_sid }]
        );
    }
}
