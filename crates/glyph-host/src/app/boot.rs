//! Boot, restore and shutdown: opening outputs, loading and saving the Stage layout.

use super::*;
use term_session::Target;

use crate::terminal_plan::BootPending;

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

        let (initial_size, primary_out) = self.open_primary_output(event_loop)?;

        self.bind_control_server();
        self.bind_surface_port();
        self.start_wayland(initial_size, primary_out);
        self.start_fleet_bridge();
        self.init_palette_and_clipboard(event_loop);
        self.start_watchers();
        let preloaded_state = self.reopen_saved_terminals();
        self.open_initial_repo_scene();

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

        self.launch_initial_apps();
        Ok(())
    }

    /// The primary OS output window, and the StageCompositor on its format.
    fn open_primary_output(
        &mut self,
        event_loop: &ActiveEventLoop,
    ) -> Result<((u32, u32), OutputId), String> {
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
        Ok((initial_size, primary_out))
    }

    fn bind_control_server(&mut self) {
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
    }

    /// The out-of-process SHM `FrameRing` SurfacePort.
    fn bind_surface_port(&mut self) {
        match resolve_surface_socket(self.opts.surface_socket.as_deref(), &self.opts.termd_ns)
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
        self.perf_hud_layer = self.alloc_layer_id();
        self.settings_layer = self.alloc_layer_id();
    }

    /// Zero-timer file watchers for `--stage-shader-dir` and live config.
    /// Always loads/watches explicit `--stage-config`, and also the default config path
    /// when it already exists on disk so `PatchConfig --persist` survives restart consistently.
    fn start_watchers(&mut self) {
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
    fn reopen_saved_terminals(&mut self) -> Option<StageStateFile> {
        let mut preloaded_state = self.load_persisted_state_for_boot();
        if let Some(saved) = preloaded_state.as_mut() {
            saved.read_groups();
        }
        // Saved windows reopen from whichever group they belong to; the start group's decide
        // what boot adopts there.
        let start_group = Some(self.opts.termd_ns.clone());
        let saved_termd_ids: Option<HashSet<String>> = preloaded_state.as_ref().map(|saved| {
            saved
                .bindings
                .iter()
                .filter_map(|b| match &b.kind {
                    WindowBindingKind::Terminal { termd_id, ns, .. } if *ns == start_group => {
                        Some(termd_id.clone())
                    }
                    _ => None,
                })
                .collect()
        });

        if let Some(display) = self.wayland.display() {
            let runtime_dir = self.wayland.runtime_dir();
            self.terms
                .spawner
                .set_env(nested_wayland_terminal_env(display, runtime_dir.as_deref()));
        }
        let local = self.terms.local.clone();
        if let Some(saved) = preloaded_state.as_ref() {
            // The ids the file saw are its own namespace's.
            if saved.namespace == self.opts.termd_ns {
                self.terms.known_local = saved
                    .known_terminals
                    .as_ref()
                    .map(|ids| ids.iter().cloned().collect());
            }
            for binding in &saved.bindings {
                if let WindowBindingKind::Terminal {
                    termd_id,
                    title,
                    ns: Some(ns),
                } = &binding.kind
                {
                    let target = if *ns == self.opts.termd_ns {
                        local.clone()
                    } else {
                        let target = Target::namespace(ns.as_str());
                        self.terms.dir.watch(&target);
                        target
                    };
                    let _ = self.open_terminal_window(
                        target,
                        termd_id.clone(),
                        Some(title.clone()),
                        "connecting to g3d-termd",
                        SplitPlacement::Default,
                        true,
                    );
                }
            }
        }
        let saved_elsewhere = preloaded_state.as_ref().is_some_and(|saved| {
            saved.bindings.iter().any(
                |b| matches!(&b.kind, WindowBindingKind::Terminal { ns, .. } if *ns != start_group),
            )
        });
        self.terms.boot = Some(BootPending {
            saved: saved_termd_ids,
            shell_decided: false,
            saved_elsewhere,
        });
        self.terms.dir.watch(&local);
        self.terms.dir.watch_local_groups(None);
        preloaded_state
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

    pub(super) fn apply_persisted_state(&mut self, primary_out: OutputId, saved: StageStateFile) {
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
                    if let (Some(ns), Some(tid)) = (local_group(t.target()), t.termd_id()) {
                        live_terminals.push((win_id, ns.to_owned(), tid.to_owned()));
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
            self.clear_user_orbits();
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
        self.terms.folds = saved.dock_folds;
        match saved.dock.map(|dock| dock.validate().map(|()| dock)) {
            Some(Ok(dock)) => {
                self.dock.set_config(dock);
                self.dock_changed();
            }
            Some(Err(err)) => log::warn!(
                "glyph-host: ignoring invalid dock in {}: {err}",
                self.state_path.display()
            ),
            None => {}
        }
    }

    /// Every dock change (drag, keys, palette, Settings, Escape reverting a drag, the state file
    /// at boot) ends here: the dock layers show it and the state file saves it.
    pub(super) fn dock_changed(&mut self) {
        self.sync_dock_layers_all();
        self.mark_state_dirty();
    }

    pub(super) fn build_stage_state(&self) -> StageStateFile {
        let mut bindings = Vec::with_capacity(self.wm.windows.len());
        for (&window_id, win) in &self.wm.windows {
            let kind = match self.providers.get(&win.surface) {
                Some(HostProvider::Terminal(t)) => {
                    if let (Some(ns), Some(termd_id)) = (local_group(t.target()), t.termd_id()) {
                        WindowBindingKind::Terminal {
                            termd_id: termd_id.to_owned(),
                            title: win.title.clone(),
                            ns: Some(ns.to_owned()),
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
        let mut state = StageStateFile::new(&self.opts.termd_ns, self.wm.snapshot(), bindings);
        state.known_terminals = self
            .terms
            .known_local
            .as_ref()
            .map(|ids| ids.iter().cloned().collect());
        state.dock = Some(self.dock.config().clone());
        state.dock_folds = self.terms.folds.clone();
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
}

/// The local group (termd namespace) a terminal window's target names; `None` for a remote one.
fn local_group(target: &Target) -> Option<&str> {
    match target {
        Target::Namespace(ns) | Target::NamespaceIn { ns, .. } => Some(ns),
        Target::Socket(_) | Target::BusStream { .. } => None,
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
        }
    }

    fn read_json(path: &Path) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(path).expect("written")).expect("json")
    }

    /// Keys, palette and Escape reverting a drag all reach the state file, never stage.json.
    #[test]
    fn every_dock_change_is_saved_in_the_state_file_only() {
        let dir = private_dir("dock-state-only");
        let config = dir.0.join("stage.json");
        let original = br#"{"wm":{"gap":3.0}}"#;
        std::fs::write(&config, original).unwrap();
        let mut app = test_app(&dir.0);
        app.booted = true;
        app.apply_watched_config_text(original, true);
        let dock = |app: &StageApp| {
            let state = read_json(&app.state_path);
            serde_json::from_value::<DockConfig>(state["dock"].clone()).expect("state has a dock")
        };

        app.dock.toggle_collapsed();
        app.dock_changed();
        assert!(app.autosave.is_dirty());
        assert!(app.write_stage_state());
        assert!(dock(&app).collapsed);

        app.dock.toggle_collapsed();
        app.dock.toggle_minimap();
        app.dock_changed();
        assert!(app.write_stage_state());
        assert!(!dock(&app).minimap_visible);

        // A resize drag saved halfway, then reverted by Escape.
        let (out, viewport) = (OutputId(1), (1440.0, 900.0));
        let dock_rect = Rect2D::new(0.0, 0.0, 240.0, 900.0);
        let at = |x| Vec2::new(x, 400.0);
        let press = app.dock.on_mouse_press(
            out,
            at(238.0),
            viewport,
            Some(dock_rect),
            None,
            glyph_port::MouseButton::Left,
        );
        assert!(press.consumed && app.dock.is_resizing());
        assert!(
            app.dock
                .on_mouse_move(out, at(338.0), viewport)
                .config_mutated
        );
        app.dock_changed();
        assert!(app.write_stage_state());
        assert_eq!(dock(&app).width, 340.0);
        assert!(app.dock.cancel_drag_revert());
        app.dock_changed();
        assert!(app.autosave.is_dirty());
        assert!(app.write_stage_state());
        assert_eq!(dock(&app).width, 240.0);

        assert_eq!(std::fs::read(&config).unwrap(), original);
    }

    /// stage.json's dock starts Stage when the state file has none; after that, the state file's
    /// dock wins and an edit to stage.json leaves the dock alone.
    #[test]
    fn the_state_files_dock_wins_over_stage_json_after_boot() {
        let dir = private_dir("dock-state-wins");
        let mut app = test_app(&dir.0);
        let file = br#"{"dock":{"side":"left","width":260.0}}"#;
        app.apply_watched_config_text(file, true);
        assert_eq!(app.dock.config().width, 260.0);

        app.dock.set_config(moved_dock());
        app.dock_changed();
        app.apply_watched_config_text(
            br#"{"dock":{"side":"left","width":260.0},"wm":{"gap":5.0}}"#,
            false,
        );
        assert_eq!(app.dock.config(), &moved_dock());
        assert_eq!(app.live_config.dock, moved_dock());
        assert_eq!(app.live_config.wm.gap, 5.0);
    }

    /// A group folded in the dock's list is still folded after a restart. A state file from
    /// before folds were saved starts with the usual ones.
    #[test]
    fn a_groups_fold_survives_a_restart() {
        let dir = private_dir("dock-folds");
        let header =
            |app: &StageApp| app.build_hidden_terminal_entries(Instant::now(), &[])[0].clone();
        let restarted = || {
            let mut app = test_app(&dir.0);
            let saved = app.load_persisted_state_for_boot().expect("a saved state");
            app.apply_persisted_state(OutputId(1), saved);
            app
        };
        let mut app = test_app(&dir.0);
        app.booted = true;
        let start = header(&app);
        assert_eq!(start.group, Some(false), "the start group starts open");
        app.toggle_group_fold(&start.termd_id);
        assert!(app.autosave.is_dirty());
        assert!(app.write_stage_state());
        assert_eq!(header(&restarted()).group, Some(true));

        let mut older = read_json(&app.state_path);
        let folds = older.as_object_mut().unwrap().remove("dock_folds");
        assert!(folds.is_some(), "the folds are in the state file");
        std::fs::write(&app.state_path, older.to_string()).unwrap();
        assert_eq!(header(&restarted()).group, Some(false));
    }
}
