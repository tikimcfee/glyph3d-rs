//! Opening the wall: the window and renderer, termd connect, adopt and revive,
//! fonts and text knobs, and resizing.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use wall_core::geom::Point;
use wall_core::input::Platform;
use wall_core::layout::Size;
use wall_core::model::CellGeometry;
use wall_core::wall::{
    screen_lookup, CharWidths, TerminalAppeared, Wall, WallOptions as RulesOptions,
};
use winit::event_loop::ActiveEventLoop;

use term_session::Sessions;
use wall_render::renderer::{WallRenderer, WALL_DEPTH_FORMAT};
use wall_render::style::WallStyle;

#[cfg(target_os = "linux")]
use super::clipboard::LinuxPrimaryClipboard;
use super::{
    epoch_now_ms, frame::RenderIds, is_local_agent_panel_id, panel_pad, preserved_live_ids,
    restored_local_exited_appeared, restored_remote_failure_state, App, Gfx, Terminals, Wake,
    WORLD_CELL_HEIGHT,
};

/// A daemon answers on the wall's namespace again (one the passive watcher found, or the
/// fresh one a new terminal started): swap it in, tell the wall, and adopt what it holds.
/// `false` when no daemon was waiting to be handed over.
pub(super) fn adopt_returned_termd(
    wall: &mut Wall,
    sessions: &mut Sessions,
    render_ids: &mut RenderIds,
    renderer: Option<&mut WallRenderer>,
) -> bool {
    let Some(live_ids) = sessions.take_reconnected() else {
        return false;
    };
    log::info!("termd came back ({} terminal(s))", live_ids.len());
    let welcome = sessions.hub().welcome();
    wall.on_termd_welcome(
        welcome.instance.as_deref().unwrap_or(""),
        &welcome.features,
        epoch_now_ms(),
    );
    wall.dismiss_termd_lost();
    let preserve_ids = preserved_live_ids(wall, &live_ids);
    if !preserve_ids.is_empty() {
        wall.set_live_terminals(&preserve_ids);
    }
    let keep_render_ids: Vec<String> = preserve_ids
        .iter()
        .cloned()
        .chain(sessions.ids().map(str::to_owned))
        .chain(wall.model().order().iter().cloned())
        .collect();
    render_ids.retain_live(&keep_render_ids, renderer);
    for id in &live_ids {
        match sessions.adopt(id) {
            Ok((cols, rows)) => {
                let mut appeared =
                    TerminalAppeared::adopted(id.clone(), u32::from(cols), u32::from(rows));
                if let Some(title) = sessions.default_title_for(id) {
                    appeared = appeared.with_title(title);
                }
                if let Some(state) = sessions.conn_state(id) {
                    appeared = appeared.with_conn_state(state.clone());
                }
                if let Some(role) = sessions.role(id) {
                    appeared = appeared.with_role(role);
                }
                appeared = appeared
                    .with_owner(sessions.owner(id).cloned())
                    .with_last_writer(sessions.last_writer(id).cloned());
                wall.terminal_appeared(appeared);
            }
            Err(e) => {
                log::error!("{e}");
                wall.terminal_adopt_failed(id);
            }
        }
    }
    wall.set_connected(true);
    true
}

/// A person asked for a terminal and the wall's namespace is gone (it was stopped, or
/// lost): start a fresh termd for it, as the outage notice says a new terminal does, and
/// take it over as any daemon that comes back. Does nothing while a daemon answers. Until
/// 2026-11-27 the spawn that follows just failed on the dead connection, into the log.
pub(super) fn revive_gone_termd(
    wall: &mut Wall,
    sessions: &mut Sessions,
    render_ids: &mut RenderIds,
    renderer: Option<&mut WallRenderer>,
) {
    if !sessions.primary_gone() {
        return;
    }
    match sessions.revive() {
        Ok(_) => {
            adopt_returned_termd(wall, sessions, render_ids, renderer);
        }
        // The spawn after this fails too, and says so on the wall.
        Err(e) => log::error!("{e}"),
    }
}

/// Where the wall keeps its state between runs (`wall_core::store::default_store_dir`).
pub(super) fn store_dir() -> PathBuf {
    wall_core::store::default_store_dir()
}

impl App {
    /// Pull the connected daemon's live `status` document (or `WELCOME` metadata
    /// on first connect if `status` is unavailable) into [`Wall::on_termd_status`].
    pub(super) fn refresh_termd_status(&mut self) {
        let (Some(wall), Some(Terminals::Live(sessions))) = (&mut self.wall, &self.terms) else {
            return;
        };
        sessions.set_live_status_updates(wall.store().status_window().open);
        if !wall.model().connected() {
            return;
        }
        let now_ms = epoch_now_ms();
        let doc = match sessions.hub().status() {
            Ok(val) => val,
            Err(_) => {
                // Never overwrite a real status document (or `had_terminals`) with an empty
                // synthetic doc when the daemon is disconnecting or shutting down.
                if wall.termd().doc().is_some() {
                    return;
                }
                let welcome = sessions.hub().welcome();
                let terms: Vec<serde_json::Value> = sessions
                    .ids()
                    .map(|id| {
                        let (cols, rows) = sessions.screen(id).map_or((0, 0), |s| (s.cols, s.rows));
                        serde_json::json!({ "id": id, "cols": cols, "rows": rows })
                    })
                    .collect();
                serde_json::json!({
                    "daemon": {
                        "version": welcome.daemon,
                        "engine": welcome.engine,
                        "ns": welcome.ns,
                        "pid": welcome.pid,
                    },
                    "terminals": terms,
                })
            }
        };
        let _ = wall.on_termd_status(doc, now_ms);
    }

    pub(super) fn open(&mut self, event_loop: &ActiveEventLoop) {
        let opts = self.opts.take().expect("the window opens once");
        self.exit_after = opts.exit_after;
        self.persistent_ns.clone_from(&opts.namespace);
        self.run_mode_info =
            (opts.namespace.is_some() && opts.exit_after.is_none()).then(crate::run_mode::detect);

        let proxy_ctl = self.proxy.clone();
        let gate_ctl = self.wakes.clone();
        let control_wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if !gate_ctl
                .pending
                .swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                let _ = proxy_ctl.send_event(Wake);
            }
        });
        // Single-owner gate per namespace: refuse before creating a second GPU
        // window, opening a second `WallStore` writer, or stealing `Role::Own`
        // size ownership from the running wall window.
        if let Some(ns) = &opts.namespace {
            let _s = wall_render::startup::span("control_socket_bind");
            match wall_control::Server::bind(&wall_control::Target::namespace(ns.clone()), control_wake.clone()) {
                Ok(server) => self.control = Some(server),
                // Started by a mode switch: the wall holding the namespace is the one
                // this replaces. It is asked to quit only now, with this one booted.
                Err(wall_control::Error::AlreadyRunning { .. }) if crate::run_mode::takeover_requested() => {
                    let target = wall_control::Target::namespace(ns.clone());
                    match crate::run_mode::take_over(&target, control_wake.clone()) {
                        Ok(server) => self.control = Some(server),
                        Err(e) => {
                            eprintln!("error: could not take namespace `{ns}` over: {e}");
                            std::process::exit(1);
                        }
                    }
                }
                Err(wall_control::Error::AlreadyRunning { path, .. }) => {
                    eprintln!(
                        "error: another wall window is already open on namespace `{ns}` ({}); close it first or choose another namespace with --wall-ns",
                        path.display()
                    );
                    std::process::exit(1);
                }
                // Without the lock this wall could not tell a live wall on its
                // namespace from none, and would open beside it.
                Err(e @ wall_control::Error::Lock { .. }) => {
                    eprintln!("error: namespace `{ns}`: {e}");
                    std::process::exit(1);
                }
                Err(e) => log::warn!("the wall's control socket is not open, so wallctl cannot reach this window: {e}"),
            }
        }

        // The terminals: coalesce duplicate queued `Wake`s and suppress wakes
        // while a surface redraw is already armed (`draw` pumps before building).
        let proxy_sess = self.proxy.clone();
        let gate_sess = self.wakes.clone();
        let session_wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if !gate_sess
                .redraw_armed
                .load(std::sync::atomic::Ordering::SeqCst)
                && !gate_sess
                    .pending
                    .swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                let _ = proxy_sess.send_event(Wake);
            }
        });
        // Start `g3d-termd` connect/spawn/list/adopt off the window thread right away so it
        // overlaps macOS AppKit window creation and never blocks Frame 1. Peek saved terminal ids
        // so boot restores only previously-open `agents`-ns panels instead of adopting every agent.
        let store = store_dir();
        let pending_termd = opts.namespace.as_ref().map(|ns| {
            let saved_ids = wall_core::store::WallStore::open(&store, ns).known_terminal_ids();
            wall_render::startup::PendingTermd::spawn_for_wall(
                ns.clone(),
                opts.extra_namespaces.clone(),
                Some(saved_ids),
                session_wake.clone(),
            )
        });
        let window = {
            let _s = wall_render::startup::span("window_create");
            let (win_attrs, restore_fullscreen) =
                self.win
                    .prepare_open(event_loop, &store, opts.namespace.as_deref());
            let w = Arc::new(
                event_loop
                    .create_window(win_attrs)
                    .expect("window creation failed"),
            );
            if restore_fullscreen {
                w.set_fullscreen(Some(winit::window::Fullscreen::Borderless(None)));
            }
            w.set_ime_allowed(true);
            w
        };
        let (surface, format, config, depth) = {
            let _s = wall_render::startup::span("surface_configure");
            let surface = self
                .ctx
                .instance
                .create_surface(window.clone())
                .expect("surface creation failed");
            let caps = surface.get_capabilities(&self.ctx.adapter);
            let format = caps
                .formats
                .iter()
                .copied()
                .find(|f| f.is_srgb())
                .unwrap_or(caps.formats[0]);
            let size = window.inner_size();
            let present_mode = {
                let want = std::env::var("GLYPH_WALL_PRESENT_MODE").ok();
                let pick = match want.as_deref().map(str::trim) {
                    Some(s) if s.eq_ignore_ascii_case("immediate") => wgpu::PresentMode::Immediate,
                    Some(s) if s.eq_ignore_ascii_case("mailbox") => wgpu::PresentMode::Mailbox,
                    Some(s) if s.eq_ignore_ascii_case("fifo") => wgpu::PresentMode::Fifo,
                    _ => {
                        // Prefer Mailbox when the driver offers it (Linux Vulkan: tear-free,
                        // non-blocking latest-frame replacement); Metal exposes Fifo + Immediate
                        // so it stays tear-free Fifo with triple-buffered drawables below.
                        if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
                            wgpu::PresentMode::Mailbox
                        } else {
                            wgpu::PresentMode::Fifo
                        }
                    }
                };
                if caps.present_modes.contains(&pick) {
                    pick
                } else {
                    wgpu::PresentMode::Fifo
                }
            };
            let config = wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                format,
                color_space: wgpu::SurfaceColorSpace::Auto,
                width: size.width.max(1),
                height: size.height.max(1),
                present_mode,
                // Triple buffering (2 queued / 3 drawables on Metal, matching `windowed/app.rs`):
                // on an on-demand wall the swapchain has 0 queued frames when typing, so idle
                // echo latency is unaffected while continuous panning/zooming absorbs single-frame
                // jitter instead of stalling for two vsyncs (30 FPS cliff).
                desired_maximum_frame_latency: 2,
                alpha_mode: caps.alpha_modes[0],
                view_formats: vec![],
            };
            surface.configure(&self.ctx.device, &config);
            let depth = glyph_gpu::create_depth(
                &self.ctx.device,
                WALL_DEPTH_FORMAT,
                config.width,
                config.height,
            );
            (surface, format, config, depth)
        };

        let mut initial_style = WallStyle::default();
        initial_style.apply_style_config(&opts.initial_config.style);
        let mut renderer = if self.exit_after.is_some() {
            WallRenderer::new(
                &self.ctx.device,
                &self.ctx.queue,
                &opts.emoji_sheet,
                format,
                initial_style.clone(),
            )
        } else {
            WallRenderer::new_fast(
                &self.ctx.device,
                &self.ctx.queue,
                &self.ctx.adapter,
                &opts.emoji_sheet,
                format,
                initial_style.clone(),
                control_wake,
            )
        };
        let metrics = renderer.metrics();
        let cell_scale = WORLD_CELL_HEIGHT / metrics.cell_height;
        let pad = panel_pad(wall_core::config::TERMINAL_INSET_DEFAULT);
        renderer.style_mut().panel_padding = pad / cell_scale;
        #[cfg(target_os = "linux")]
        let linux_primary = LinuxPrimaryClipboard::new(&window);
        let sf = self
            .win
            .finish_open(&window, initial_style, renderer.style_mut());

        // The rules, at the renderer's cell size and the window's viewport.
        let namespace = opts
            .namespace
            .clone()
            .unwrap_or_else(|| "pattern".to_string());
        let mut born_config = wall_core::config::WallConfig::default();
        wall_core::live_config::apply_knobs_to_wall_config(
            &mut born_config,
            &opts.initial_config.knobs,
        );
        let rules = RulesOptions {
            born_config,
            geometry: CellGeometry::with_padding(
                f64::from(metrics.cell_width * cell_scale),
                f64::from(metrics.cell_height * cell_scale),
                f64::from(pad),
                f64::from(pad),
            ),
            char_widths: CharWidths::from_unit_width(f64::from(
                metrics.cell_width / metrics.cell_height,
            )),
            platform: Platform::host(),
            viewport: Size::new(f64::from(config.width) / sf, f64::from(config.height) / sf),
            scale_factor: sf,
            namespace: namespace.clone(),
            ..RulesOptions::default()
        };
        let mut wall = {
            let _s = wall_render::startup::span("wall_store_load");
            if opts.namespace.is_some() {
                Wall::open(store, namespace.clone(), rules)
            } else {
                Wall::in_memory(rules)
            }
        };
        wall.set_history(Box::new(wall_history::LinearHistory::new()));
        if let Some(info) = &self.run_mode_info {
            wall.set_run_mode(info.clone());
        }

        let terms = if opts.namespace.is_some() {
            Terminals::Connecting
        } else {
            let screen = wall_render::test_pattern::build_primary_screen();
            wall.terminal_appeared(
                TerminalAppeared::new("pattern", u32::from(screen.cols), u32::from(screen.rows))
                    .with_title(screen.title.clone()),
            );
            wall.run("wall.fit");
            Terminals::Fixed(BTreeMap::from([("pattern".to_string(), screen)]))
        };

        self.gfx = Some(Gfx {
            #[cfg(feature = "egui-ui")]
            ui: None,
            #[cfg(target_os = "linux")]
            linux_primary,
            renderer,
            depth,
            surface,
            config,
            window,
            cell_scale,
        });
        self.wall = Some(wall);
        self.terms = Some(terms);
        self.starting_termd = pending_termd.is_some();
        self.pending_termd = pending_termd;
        self.sync_font_and_text_knobs(None);
        self.apply_effects();
        self.serve_control();
        // Paint and present Frame 1 (drafting paper) immediately — before waiting on any
        // `termd` spawn/adopt/status RPC, egui init, or background shapes/cells pipelines.
        if self.exit_after.is_none() {
            self.draw(true);
        }
        let agent_opts = (opts.agent_options)().unwrap_or_else(|e| {
            log::warn!("{e}");
            wall_agents::WallAgentsOptions::default()
        });
        self.agent_program = Some(agent_opts.cli.program.clone());
        // An attach terminal runs the `agent` this wall's own feed runs, when that is a
        // binary the wall found: one CLI and one store for what is listed and what is
        // attached (a configured `agent_binary` included), and a test's stub CLI the only
        // one its terminals can reach. A bare name (nothing found) is left to the terminal.
        if let Some(wall) = &mut self.wall {
            let program = &agent_opts.cli.program;
            wall.set_agent_program(
                program
                    .is_absolute()
                    .then(|| program.to_string_lossy().into_owned()),
            );
        }
        // The focus goes out through the same `agent` (`wall.focus.publish`; off by default).
        if let (Some(ns), None) = (&opts.namespace, opts.exit_after) {
            self.focus_publisher = Some(crate::focus_publish::FocusPublisher::start(
                agent_opts.cli.program.clone(),
                ns.clone(),
                Arc::clone(&session_wake),
            ));
            let os_queue = Arc::clone(&self.os_event_queue);
            let proxy_os = self.proxy.clone();
            let gate_os = Arc::clone(&self.wakes);
            self.os_events = Some(crate::os_events::OsEventListeners::start(Arc::new(
                move |reason| {
                    if let Ok(mut guard) = os_queue.lock() {
                        if guard.back() != Some(&reason) {
                            guard.push_back(reason);
                        }
                    }
                    if !gate_os
                        .pending
                        .swap(true, std::sync::atomic::Ordering::SeqCst)
                    {
                        let _ = proxy_os.send_event(Wake);
                    }
                },
            )));
        }
        self.runtime_config = opts.initial_config;
        self.cli_overrides = opts.cli_overrides;
        self.config_reloader = opts.reload_config;
        if self.exit_after.is_none()
            && self.config_reloader.is_some()
            && !opts.watch_config_paths.is_empty()
        {
            let pending = Arc::clone(&self.config_reload_pending);
            let proxy_cfg = self.proxy.clone();
            let gate_cfg = Arc::clone(&self.wakes);
            self.config_watcher = crate::config_watch::ConfigWatcher::start(
                opts.watch_config_paths,
                Arc::new(move || {
                    pending.store(true, std::sync::atomic::Ordering::Release);
                    if !gate_cfg
                        .pending
                        .swap(true, std::sync::atomic::Ordering::SeqCst)
                    {
                        let _ = proxy_cfg.send_event(Wake);
                    }
                }),
            );
        }
        self.agents = Some(wall_agents::WallAgents::with_options(
            agent_opts,
            session_wake,
        ));
        self.poll_pending_termd();
        self.sync_macos_option_as_alt();
        self.perf.mark_opened(&self.proxy);
        self.redraw();
    }

    /// Lazily runs `agent bus status --json` once on a background thread when the wall first needs
    /// a remote terminal (boot restore or `AttachTerminal`), keeping idle walls at zero `agent`
    /// invocations while still discovering custom `<rmuxai data dir>/bus/stream.sock` paths.
    pub(super) fn ensure_stream_discovered(&mut self) {
        if self.stream_discovery_started || self.exit_after.is_some() {
            return;
        }
        self.stream_discovery_started = true;
        let Some(prog) = self.agent_program.clone() else {
            return;
        };
        if term_session::default_stream_socket_path(Some(&prog)).is_some_and(|p| p.exists()) {
            return;
        }
        let proxy = self.proxy.clone();
        let gate = self.wakes.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("wall-stream-discover".into())
            .spawn(move || {
                let path = term_session::discover_stream_socket(Some(&prog));
                let _ = tx.send(path);
                if !gate.pending.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    let _ = proxy.send_event(crate::wake::Wake);
                }
            });
        self.stream_socket_rx = Some(rx);
    }

    /// Attach `g3d-termd` sessions once the background connect/spawn/list/adopt thread completes.
    pub(super) fn poll_pending_termd(&mut self) -> bool {
        let Some(res) = self.pending_termd.as_ref().and_then(|p| p.try_take()) else {
            return false;
        };
        self.pending_termd = None;
        self.starting_termd = false;
        match res {
            Ok(mut ready) => {
                let welcome = ready.sessions.hub().welcome().clone();
                if let Some(path) =
                    term_session::default_stream_socket_path(self.agent_program.as_deref())
                {
                    ready.sessions.set_remote_stream_socket(path);
                }
                if let Some(wall) = &self.wall {
                    ready
                        .sessions
                        .set_bold_is_bright(wall.config().bold_is_bright);
                }
                // Reconcile extra namespaces if a live config reload changed them while initial
                // `g3d-termd` startup was still in flight, filtering any detached terminals out of
                // `ready.adopted` and `ready.live_ids` so zero sessionless ghost panels mount.
                let mut live_ids = ready.live_ids;
                let mut adopted = ready.adopted;
                if !self.cli_overrides.extra_namespaces {
                    let saved_agents = self.wall.as_ref().map(|w| w.store().known_terminal_ids());
                    reconcile_boot_extra_namespaces(
                        &mut ready.sessions,
                        &mut adopted,
                        &mut live_ids,
                        &self.runtime_config.extra_namespaces,
                        saved_agents,
                    );
                }
                let agents_extra = ready.sessions.is_extra_connected("agents");
                let mut appeared_list = Vec::with_capacity(adopted.len());
                for (id, cols, rows) in adopted {
                    let mut appeared =
                        TerminalAppeared::adopted(id.clone(), u32::from(cols), u32::from(rows));
                    if let Some(title) = ready.sessions.default_title_for(&id) {
                        appeared = appeared.with_title(title);
                    }
                    if let Some(state) = ready.sessions.conn_state(&id) {
                        appeared = appeared.with_conn_state(state.clone());
                    }
                    if let Some(role) = ready.sessions.role(&id) {
                        appeared = appeared.with_role(role);
                    }
                    appeared_list.push(appeared);
                }
                let restore_now_ms = epoch_now_ms();
                // Preserve saved local `agents` extra-ns panels (`gx-*` / `agents/agent-*`) whose
                // PTY is not currently running at boot: include them in `live_ids` so `store.prune`
                // never drops their layout/group, and mount them as dismissible `[exited]` cards
                // until explicit cleanup seed, resume, or user Dismiss (matching saved remote cards).
                let saved_local_agent_ids: Vec<String> = self
                    .wall
                    .as_ref()
                    .map(|w| {
                        w.store()
                            .known_terminal_ids()
                            .into_iter()
                            .filter(|id| {
                                is_local_agent_panel_id(id)
                                    && !live_ids.iter().any(|live| live == id)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                for local_id in &saved_local_agent_ids {
                    live_ids.push(local_id.clone());
                    appeared_list.push(restored_local_exited_appeared(
                        local_id,
                        &ready.sessions,
                        restore_now_ms,
                    ));
                }
                // Migrate any legacy `<name>@<host>` shorthand keys persisted before Stage 2 onto
                // canonical `<host>/agents/agent-<name>` keys before collecting `saved_remote_ids`
                // so boot restores them instead of pruning their layout (A1 / B7).
                if let Some(wall) = &mut self.wall {
                    let migrated = wall.migrate_legacy_remote_shorthand_ids();
                    if !migrated.is_empty() {
                        log::info!(
                            "migrated {} legacy shorthand remote panel id(s) to canonical keys",
                            migrated.len()
                        );
                    }
                }
                // Restore any saved remote `<host>/<ns>/<terminal>` panels non-blockingly through
                // `rmuxai` `stream.sock` (`1 RTT` pipelined `attach_batch` per `(host, ns)`).
                // Always include saved remote ids in `live_ids` so `store.prune` never deletes
                // saved positions, names, or groups while dialing; failed restores mount as `Lost`
                // (A2 fail loud on `BusStreamUnavailable`) or `Reconnecting(HostOffline)`.
                let saved_remote_ids: Vec<String> = self
                    .wall
                    .as_ref()
                    .map(|w| {
                        w.store()
                            .known_terminal_ids()
                            .into_iter()
                            .filter(|id| wall_core::conn::is_remote_terminal_id(id))
                            .collect()
                    })
                    .unwrap_or_default();
                let has_legacy_remote_attached = self.wall.as_ref().is_some_and(|w| {
                    w.store().attached_entries().iter().any(|(id, target)| {
                        !wall_core::conn::is_remote_terminal_id(id)
                            && !super::is_local_agent_panel_id(id)
                            && target
                                .split_once('@')
                                .is_some_and(|(a, h)| !a.trim().is_empty() && !h.trim().is_empty())
                    })
                });
                if !saved_remote_ids.is_empty() || has_legacy_remote_attached {
                    self.ensure_stream_discovered();
                }
                for remote_id in &saved_remote_ids {
                    live_ids.push(remote_id.clone());
                    match ready.sessions.attach_remote_restored(remote_id) {
                        Ok(term_session::RemoteAttachOutcome::Attached {
                            cols,
                            rows,
                            conn_state,
                            role,
                        }) => {
                            let mut appeared = TerminalAppeared::adopted(
                                remote_id.clone(),
                                u32::from(cols),
                                u32::from(rows),
                            )
                            .with_conn_state(conn_state)
                            .with_role(role)
                            .with_owner(ready.sessions.owner(remote_id).cloned())
                            .with_last_writer(ready.sessions.last_writer(remote_id).cloned());
                            if let Some(title) = ready.sessions.default_title_for(remote_id) {
                                appeared = appeared.with_title(title);
                            }
                            appeared_list.push(appeared);
                        }
                        Ok(term_session::RemoteAttachOutcome::Pending) => {
                            // Bridge is starting in the background; `pump()` will mount the panel
                            // (or a `Lost` card on failure) when `RemoteAttached`/`RemoteAttachFailed`
                            // arrives, while `live_ids` already protects its saved store state.
                        }
                        Err(err) => {
                            log::info!(
                                "mounting saved remote terminal {remote_id} as Lost on restore: {err}"
                            );
                            let mut appeared = TerminalAppeared::adopted(remote_id.clone(), 80, 24)
                                .with_role(wall_core::conn::Role::Attach)
                                .with_conn_state(restored_remote_failure_state(
                                    remote_id,
                                    &err,
                                    restore_now_ms,
                                ));
                            if let Some(title) = ready.sessions.default_title_for(remote_id) {
                                appeared = appeared.with_title(title);
                            }
                            appeared_list.push(appeared);
                        }
                    }
                }
                self.terms = Some(Terminals::Live(Box::new(ready.sessions)));
                if let Some(wall) = &mut self.wall {
                    wall.set_agents_extra_connected(agents_extra);
                    wall.on_termd_welcome(
                        welcome.instance.as_deref().unwrap_or(""),
                        &welcome.features,
                        restore_now_ms,
                    );
                    wall.set_live_terminals(&live_ids);
                    for appeared in appeared_list {
                        wall.terminal_appeared(appeared);
                    }
                    wall.set_connected(true);
                    if live_ids.is_empty() {
                        wall.run("wall.spawn");
                    }
                }
                self.apply_effects();
                if let Some(wall) = &mut self.wall {
                    fit_wall_after_boot(wall);
                }
                self.apply_effects();
                self.refresh_termd_status();
                self.pump(false);
                if let Ok(hover_id) = std::env::var("GLYPH_WALL_HOVER") {
                    let hover_pt = self.wall.as_mut().and_then(|wall| {
                        let f = wall.frame();
                        let bar = f.title_bars.iter().find(|b| b.terminal_id == hover_id)?;
                        let sb = f.camera.to_screen_box(bar.rect, f.viewport.w, f.viewport.h);
                        Some(Point::new(
                            0.5 * (sb.left + sb.right),
                            0.5 * (sb.top + sb.bottom),
                        ))
                    });
                    if let Some(pt) = hover_pt {
                        self.cursor = pt;
                        let ev = self.pointer(None);
                        if let (Some(wall), Some(terms)) = (&mut self.wall, &self.terms) {
                            wall.pointer_move(&ev, &screen_lookup(|id| terms.screen(id)));
                        }
                        self.apply_effects();
                    }
                }
                self.redraw();
            }
            Err(msg) => {
                eprintln!("error: {msg}");
                if let Some(wall) = &mut self.wall {
                    wall.notify(&msg);
                }
                self.quit = true;
            }
        }
        self.sync_macos_option_as_alt();
        true
    }

    /// Apply font family, size, line-height, and text-style knobs from `wall.config()` to the
    /// renderer and cell geometry, re-wrapping terminals to preserve panel footprints.
    pub(super) fn sync_font_and_text_knobs(&mut self, changed_key: Option<&str>) {
        let now_ms = self.now_ms();
        let (Some(g), Some(wall)) = (&mut self.gfx, &mut self.wall) else {
            return;
        };
        wall.set_now_ms(now_ms);
        let cfg = wall.config();
        let family = cfg.font_family.clone();
        let font_size = cfg.font_size;
        let line_height = cfg.line_height;
        let sf = self.win.scale_factor() as f32;
        let greek_px = cfg.greek_px as f32;
        self.win.set_base_greek_px(greek_px);
        let style = g.renderer.style_mut();
        style.panel_opacity = cfg.panel_opacity as f32;
        style.greek_px = greek_px * sf;
        style.cursor_blink_ms = cfg.cursor_blink_ms.clamp(0.0, f64::from(u32::MAX)).round() as u32;
        style.line_thickness_scale = cfg.line_thickness as f32;
        style.underline_raise = cfg.underline_raise as f32;
        style.curly_amplitude = cfg.curly_amplitude as f32;
        style.dim_alpha = cfg.dim_alpha as f32;

        // The inset is geometry too: the panels keep their size and refit.
        let font_changed = matches!(
            changed_key,
            None | Some("fontFamily" | "fontSize" | "lineHeight" | "terminalInset")
        );
        if !font_changed {
            return;
        }
        if matches!(changed_key, None | Some("fontFamily")) {
            if let Err(err) =
                g.renderer
                    .reload_font(&self.ctx.device, &self.ctx.queue, &family, line_height)
            {
                let kept = g.renderer.glyphs().active_family_name().to_string();
                log::warn!("wall font '{family}': {err}; keeping '{kept}'");
                wall.notify(&format!(
                    "font '{family}' is not installed — keeping {kept}"
                ));
                return;
            }
        } else if changed_key == Some("lineHeight") {
            let active = g.renderer.glyphs().active_family_name().to_string();
            if let Err(err) =
                g.renderer
                    .reload_font(&self.ctx.device, &self.ctx.queue, &active, line_height)
            {
                log::warn!("wall lineHeight {line_height} reload failed: {err}");
                return;
            }
        }
        let metrics = g.renderer.metrics();
        let size_factor = (font_size / wall_core::config::FONT_SIZE_DEFAULT).max(0.1) as f32;
        let active_lh = g.renderer.glyphs().line_height_scale() as f32;
        let base_cell_h = (metrics.cell_height / active_lh.max(0.1)).max(1e-4);
        g.cell_scale = (WORLD_CELL_HEIGHT * size_factor) / base_cell_h;
        let pad = panel_pad(wall.config().terminal_inset);
        g.renderer.style_mut().panel_padding = pad / g.cell_scale;
        let geom = CellGeometry::with_padding(
            f64::from(metrics.cell_width * g.cell_scale),
            f64::from(metrics.cell_height * g.cell_scale),
            f64::from(pad),
            f64::from(pad),
        );
        wall.set_geometry_preserving_panels(geom);
        wall.set_char_widths(CharWidths::from_unit_width(f64::from(
            metrics.cell_width / metrics.cell_height.max(1e-6),
        )));
    }

    pub(super) fn resize(&mut self, width: u32, height: u32) {
        let Some(g) = &mut self.gfx else { return };
        let Some(sync) = self.win.on_resize(
            &g.window,
            width,
            height,
            g.renderer.style_mut(),
            self.wall.as_mut(),
        ) else {
            self.sync_agents_visibility();
            return;
        };
        g.config.width = sync.physical_width;
        g.config.height = sync.physical_height;
        g.surface.configure(&self.ctx.device, &g.config);
        g.depth = glyph_gpu::create_depth(
            &self.ctx.device,
            WALL_DEPTH_FORMAT,
            sync.physical_width,
            sync.physical_height,
        );
        self.sync_agents_visibility();
        self.apply_effects();
        self.redraw();
    }
}

/// Run the post-attach initial camera fit only when startup did not adopt a saved
/// fullscreen view (`WallCore::fit_all` exits active fullscreen and clears `store.fullscreen`).
pub(super) fn fit_wall_after_boot(wall: &mut Wall) {
    if !wall.fullscreen().active() {
        wall.run("wall.fit");
    }
}

/// Reconciles `sessions`'s configured extra namespaces against `want_extra` right after initial
/// `PendingTermd` boot finishes. Detaches removed (or retargeted `role=namespace`) extra
/// namespaces and strips their unmounted terminal ids from `adopted` and `live_ids` so zero
/// sessionless ghost panels can mount on the canvas.
fn reconcile_boot_extra_namespaces(
    sessions: &mut term_session::Sessions,
    adopted: &mut Vec<(String, u16, u16)>,
    live_ids: &mut Vec<String>,
    want_extra: &[String],
    saved_agents: Option<std::collections::BTreeSet<String>>,
) {
    let active_extra = sessions.extra_namespaces();
    let mut detached: std::collections::HashSet<String> = std::collections::HashSet::new();
    for ns in &active_extra {
        if !want_extra.contains(ns) {
            detached.extend(sessions.detach_extra_namespace(ns));
        }
    }
    if !detached.is_empty() {
        adopted.retain(|(id, _, _)| !detached.contains(id));
        live_ids.retain(|id| !detached.contains(id));
    }
    let remaining_extra = sessions.extra_namespaces();
    for ns in want_extra {
        if !remaining_extra.contains(ns) {
            let role_name = ns
                .split_once('=')
                .map_or(ns.as_str(), |(role, _)| role.trim());
            let saved = if role_name == "agents" {
                saved_agents.clone()
            } else {
                None
            };
            sessions.attach_extra_namespace(ns, saved);
        }
    }
}

#[cfg(all(test, unix))]
mod boot_extra_ns_tests {
    use super::reconcile_boot_extra_namespaces;
    use std::io::{Read, Write};
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;
    use term_session::{Sessions, Target};
    use termd_client::frame::{self, ty, FrameDecoder, RepaintHead};
    use termd_client::Welcome;

    fn spawn_mock_termd(
        sock: PathBuf,
        ns: &'static str,
        terminals: Vec<&'static str>,
    ) -> (thread::JoinHandle<()>, Arc<AtomicBool>) {
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let mut stream: UnixStream = loop {
                if stop_srv.load(Ordering::Acquire) {
                    return;
                }
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::yield_now(),
                    Err(_) => return,
                }
            };
            let _ = stream.set_read_timeout(Some(Duration::from_millis(25)));
            let mut dec = FrameDecoder::default();
            let mut buf = [0u8; 4096];
            let mut got_hello = false;
            let mut next_h = 10u32;
            loop {
                if stop_srv.load(Ordering::Acquire) {
                    return;
                }
                match stream.read(&mut buf) {
                    Ok(0) => return,
                    Ok(n) => dec.feed(&buf[..n]),
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        continue;
                    }
                    Err(_) => return,
                }
                while let Some(f) = dec.next_frame().unwrap() {
                    if !got_hello {
                        got_hello = true;
                        let welcome = Welcome {
                            proto: [1, 8],
                            daemon: "g3d-termd/mock".into(),
                            engine: "mock".into(),
                            ns: Some(ns.into()),
                            pid: Some(std::process::id()),
                            features: vec!["raw".into(), "status".into()],
                            max_frame: 16 << 20,
                            instance: Some(format!("inst-{ns}")),
                            generation: Some(1),
                            holder: None,
                            conn: None,
                        };
                        stream
                            .write_all(&frame::encode_json(ty::WELCOME, 0, &welcome))
                            .unwrap();
                        continue;
                    }
                    if f.ty != ty::REQUEST {
                        continue;
                    }
                    let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                    let req = v["req"].as_u64().unwrap_or(0);
                    match v["op"].as_str() {
                        Some("list") => {
                            let list: Vec<_> = terminals
                                .iter()
                                .enumerate()
                                .map(|(i, id)| {
                                    serde_json::json!({
                                        "id": id, "handle": i + 1, "pid": 1000 + i,
                                        "argv": ["sh"], "cwd": "/", "cols": 80, "rows": 24,
                                        "title": id, "alt": false, "seq": 1, "created_at": 1,
                                        "subscribers": {"own": 0, "attach": 0, "watch": 0}
                                    })
                                })
                                .collect();
                            stream
                                .write_all(&frame::encode_json(
                                    ty::REPLY,
                                    0,
                                    &serde_json::json!({"req": req, "ok": true, "terminals": list}),
                                ))
                                .unwrap();
                        }
                        Some("subscribe") => {
                            next_h += 1;
                            let h = next_h;
                            stream
                                .write_all(&frame::encode_json(
                                    ty::REPLY,
                                    0,
                                    &serde_json::json!({
                                        "req": req, "ok": true, "handle": h,
                                        "role": "attach", "seq": 1, "cols": 80, "rows": 24
                                    }),
                                ))
                                .unwrap();
                            stream
                                .write_all(&frame::encode_repaint(
                                    h,
                                    RepaintHead {
                                        seq: 1,
                                        cols: 80,
                                        rows: 24,
                                        flags: 0,
                                    },
                                    b"READY",
                                ))
                                .unwrap();
                        }
                        _ => {
                            stream
                                .write_all(&frame::encode_json(
                                    ty::REPLY,
                                    0,
                                    &serde_json::json!({"req": req, "ok": true}),
                                ))
                                .unwrap();
                        }
                    }
                }
            }
        });
        (handle, stop)
    }

    #[test]
    fn boot_reconcile_preserves_role_equals_ns_and_filters_detached_ghost_panels() {
        let dir = PathBuf::from(format!("/tmp/g3d-bootex-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();

        let primary_t = Target::namespace_in(&dir, "prim");
        let extra_t = Target::namespace_in(&dir, "agents-dev");
        let (p_srv, p_stop) =
            spawn_mock_termd(primary_t.resolve_socket().unwrap(), "prim", vec!["t1"]);
        let (e_srv, e_stop) = spawn_mock_termd(
            extra_t.resolve_socket().unwrap(),
            "agents-dev",
            vec!["agent-a"],
        );

        let mut sessions = Sessions::open_targets(
            &primary_t,
            &[("agents".to_owned(), extra_t)],
            Arc::new(|| {}),
        )
        .unwrap();
        assert_eq!(sessions.extra_namespaces(), vec!["agents=agents-dev"]);
        let _ = sessions.adopt("t1").unwrap();
        let _ = sessions.adopt("gx-a").unwrap();

        let mut adopted = vec![("t1".to_owned(), 80, 24), ("gx-a".to_owned(), 80, 24)];
        let mut live_ids = vec!["t1".to_owned(), "gx-a".to_owned()];

        // 1. Same `role=namespace` spec on boot must NOT detach or drop adopted sessions.
        reconcile_boot_extra_namespaces(
            &mut sessions,
            &mut adopted,
            &mut live_ids,
            &["agents=agents-dev".to_owned()],
            None,
        );
        assert_eq!(sessions.extra_namespaces(), vec!["agents=agents-dev"]);
        assert!(sessions.session("gx-a").is_some());
        assert_eq!(adopted.len(), 2);
        assert_eq!(live_ids, vec!["t1", "gx-a"]);

        // 2. Removing the extra namespace during startup MUST detach `gx-a` AND strip it from
        //    `adopted` and `live_ids` so no sessionless ghost panel mounts.
        reconcile_boot_extra_namespaces(&mut sessions, &mut adopted, &mut live_ids, &[], None);
        assert!(sessions.extra_namespaces().is_empty());
        assert!(sessions.session("gx-a").is_none());
        assert_eq!(adopted, vec![("t1".to_owned(), 80, 24)]);
        assert_eq!(live_ids, vec!["t1".to_owned()]);

        drop(sessions);
        p_stop.store(true, Ordering::Release);
        e_stop.store(true, Ordering::Release);
        let _ = p_srv.join();
        let _ = e_srv.join();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod boot_fit_tests {
    use super::fit_wall_after_boot;
    use wall_core::input::Platform;
    use wall_core::layout::Size;
    use wall_core::model::{CellGeometry, MemoryStorage};
    use wall_core::store::WallStore;
    use wall_core::wall::{TerminalAppeared, Wall, WallOptions};

    #[test]
    fn boot_fit_preserves_adopted_group_fullscreen_and_saved_store_state() {
        let opts = || WallOptions {
            platform: Platform::Mac,
            geometry: CellGeometry::with_padding(0.6, 1.2, 0.4, 0.4),
            viewport: Size::new(1600.0, 1000.0),
            ..Default::default()
        };

        // 1. Session 1: create a 2-member Tile group and enter group fullscreen (persisted to store).
        let mem = MemoryStorage::new();
        let (gid, fs_sizes) = {
            let store = WallStore::with_storage(Box::new(mem.clone()), "boot-fs");
            let mut wall1 = Wall::new(store, opts());
            wall1.terminal_appeared(TerminalAppeared::new("t1", 80, 24));
            wall1.terminal_appeared(TerminalAppeared::new("t2", 80, 24));
            wall1.run("wall.group t1 t2");
            let gid = wall1.groups().group_of("t1").expect("g1");
            wall1.run(format!("wall.fullscreen on {gid}"));
            assert!(wall1.fullscreen().active());
            assert_eq!(wall1.fullscreen().group_id(), Some(gid.as_str()));
            assert!(wall1.store().fullscreen().is_some());
            let s1 = (
                wall1.terminal("t1").unwrap().cols,
                wall1.terminal("t1").unwrap().rows,
            );
            let s2 = (
                wall1.terminal("t2").unwrap().cols,
                wall1.terminal("t2").unwrap().rows,
            );
            (gid, (s1, s2))
        };

        // 2. Session 2 (restart): replay lifecycle.rs boot attach + fit_wall_after_boot.
        let store2 = WallStore::with_storage(Box::new(mem.clone()), "boot-fs");
        let mut wall2 = Wall::new(store2, opts());
        wall2.set_live_terminals(&["t1", "t2"]);
        wall2.terminal_appeared(TerminalAppeared::adopted(
            "t1",
            fs_sizes.0 .0,
            fs_sizes.0 .1,
        ));
        wall2.terminal_appeared(TerminalAppeared::adopted(
            "t2",
            fs_sizes.1 .0,
            fs_sizes.1 .1,
        ));
        wall2.set_connected(true);
        let _ = wall2.drain_effects();

        fit_wall_after_boot(&mut wall2);

        assert!(
            wall2.fullscreen().active(),
            "boot fit must not exit adopted group fullscreen"
        );
        assert_eq!(wall2.fullscreen().group_id(), Some(gid.as_str()));
        let persisted = wall2
            .store()
            .fullscreen()
            .expect("boot fit must not wipe saved fullscreen in store");
        assert_eq!(persisted.group_id.as_deref(), Some(gid.as_str()));
        // Re-reading storage confirms durable JSON still carries the fullscreen block.
        let reloaded = WallStore::with_storage(Box::new(mem), "boot-fs");
        assert_eq!(
            reloaded.fullscreen().and_then(|f| f.group_id.as_deref()),
            Some(gid.as_str())
        );

        // 3. Control: without saved fullscreen, boot fit still eases camera to frame terminals.
        let mut wall3 = Wall::in_memory(opts());
        wall3.terminal_appeared(TerminalAppeared::adopted("t1", 80, 24));
        let _ = wall3.drain_effects();
        assert!(!wall3.fullscreen().active());
        fit_wall_after_boot(&mut wall3);
        assert!(
            wall3.model().camera().moving(),
            "boot fit should still run wall.fit when not in fullscreen"
        );
    }
}
